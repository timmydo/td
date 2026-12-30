# td-editor

td-editor is a small, Wayland-native text editor with a Notepad-like window
and tabs. It is intended for ordinary text and prose, and its document view
is the pane td-mail composes in and td-news and td-mail read in. It must
also run on Linux Wayland desktops outside td. This document is the component contract and
the starting point for successive agents; the root `AGENTS.md` and
`DEVELOPMENT.md` still govern changes and submission.

## Status and scope

The `no_std` library td-editor-model owns menu state and painting, directory
admission, in-place sorting and escaped listing rows, literal completion
navigation, named commands, numeric entry, literal search
and replacement prompts, dictionary parsing, incremental scans and
report validity. It checks file-job availability, path lengths and save
preconditions, classifies failed saves and retains bounded job outcomes. It tracks input and redraw generations and captures
frame snapshots. It uses the same td-widgets document types that
td-ui re-exports. The editor keeps file reads, replay requests and
window events. The window supplies one fixed buffer for the active
command, number, search or replacement notice. Its confinement tests check both source trees.

The safe document core and `td-editor --replay` are implemented. They cover
UTF-8/file-format conversion, scalar edits and selection, bounded tabs and
undo/redo, save-snapshot state tracking, literal search/replace, paragraph
filling, Auto Fill, and logical Windows/Emacs key dispatch. The core opens no
files and reads no environment or clocks. The synchronous `files::Session`
adapter now implements bounded file baselines and atomic save I/O, separately
from the model. `--window` now connects it through one file worker to
file-backed tabs and keyboard Open/Save/Save As path prompts. Native pointer
selection, tab clicks and scrolling are connected. Native spelling loads an
explicit local dictionary through the file worker, scans on F7 in bounded
chunks, and publishes underlines and counts together. Format supplies
dictionary selection and next/previous marked-word navigation. GPU rendering
is not implemented yet. The optional native control socket now exposes
state/text, read-only clipboard metadata and scan-pinned spelling queries,
plus revision/selection-checked
edits. Native redraw/submitted/callback generations and bounded `wait-frame`
acknowledgement are connected. Remote Check Spelling returns a job ID with
bounded completion/error/cancellation history in native state. Remote New
creates an ordinary empty tab and returns its stable ID. Remote Open and
revision-pinned Save/Save As use the ordinary file worker and bounded job
history. Remote Close Tab, Quit and live close-dialog Cancel/Discard/Save/path
answers use the ordinary close coordinator. Conflict Cancel/Reload/Save As
and explicit second-stage discard-before-Reload are connected, with bounded
Reload outcomes. Ordinary Open/Save As/Dictionary path prompts also have
revision-bound remote answers; Dictionary jobs report bounded outcomes.
Directory tabs provide metadata listings, sorting, path copy and no-overwrite
rename/move. Cross-directory moves accept regular files on one filesystem.
Rename has a pinned path prompt and remote job outcome;
open tabs follow renamed paths without losing unsaved text or history.
Directory deletion uses bounded marks and an explicit permanent-deletion
confirmation, with live remote answers and historical job outcomes.
Directory `C` copies on-disk regular files without overwriting, preserving
ordinary permissions with umask applied and special permission bits stripped.
Decoded key control drives editing, menus, Find, Replace, numeric and command
entry with an exact native input-context fence. It requires real input
readiness and cannot answer file/close/conflict flows. Decoded pointer
press/move/release share native hit testing with separately tracked remote
drags. Normalized wheel frames use the shared native scroll handler and input
fence without physical axis accumulation. Read-only `prompt-state` exposes
full entry values, target validity and stored feedback alongside existing
live file-dialog IDs. Explicit non-file `prompt-answer` pins the input token,
kind and valid tab/revision before replacing an entry or using an ordinary
prompt action, without requiring focus. File-dialog authority is unchanged.
Replay emits explicit external-operation requests and does not pretend to
perform native file, clipboard or display work.
The allocation-free layout library supplies visual rows, glyph intervals,
caret affinity, pixel hit testing, vertical/page-motion calculation and
viewport scrolling. The safe UI controller connects those APIs to logical
keys, pointer selection, resize, scrolling and headless replay.
The safe reference renderer streams bitmap scene operations into a
caller-owned XRGB8888 buffer. `--preview` emits a fixed headless PPM fixture;
it is not an interactive window. Menus and status are drawn; tab clicks select
tabs and close marks emit typed requests. Native menus and file dialogs are
connected by the window adapter; remaining adapters are future work.
`--window-preview` now presents
editable scratch tabs through the real Wayland transport and SHM lifecycle.
It accepts keyboard input in both profiles, but cannot save or open user
documents. Dirty window close requires explicit discard; process termination
still loses scratch text. Ordinary invocation now opens the separate
experimental file window; `--window` remains an optional explicit alias.
It supports foreground local `$EDITOR` use (see `$EDITOR`, td-mail, and
td-jail below; td-mail itself composes in the embedded document view and
the `mail` package ships no editor); the GPU milestone is not landed. See the
file-window contract below for its narrower scheduling and close/conflict
behavior.

File-window close now has per-document Save/Discard/Cancel decisions,
including Save As for untitled tabs and cancellation during a pending save.
Save conflicts now offer Reload / Save As / Cancel. Dirty Reload requires
a separate explicit discard answer and uses an atomic model/baseline handoff.

The rules below define version 1. The separate GPU prerequisite is
described under Rendering and reuse.

The implementation uses Rust and `std`, with no external Cargo dependencies,
toolkit, libwayland, libxkbcommon, spell-check subprocess, language server,
network service, or plugin runtime. The one network path is the `ssh` child of
a window given `--remote` ("Editing another machine's files"): ssh is the
network code, and the editor listens nowhere. Font and dictionary files are data with
explicit provenance, licensing, and size limits. A new bundled dictionary is
a reviewed data input, not an undeclared host build dependency.

Production code must have no explicit panics or panicking indexing. Invalid
text, file failures, unsupported protocol input, exhausted resource budgets,
and stale commands return errors without silently losing document contents.
This is not a promise that Rust's allocator can recover from every process
out-of-memory condition. Resource admission and bounded work are required.

Wayland descriptor passing needs a small audited Linux boundary that stable
safe `std` does not supply. The document model and renderer remain safe Rust.
Before adding a syscall module, read and amend `UNSAFE.md`, define its exact
callers and descriptor ownership, and add source confinement tests. Reusing
another module does not transfer its unsafe authorization to a new crate.
The editor imports only the size-only `flistxattr` query and the
no-replace `renameat2` wrapper from the shared td-fs syscall layer.
Its confinement tests also pin the wrappers that other programs use.
td-web publishes unnamed files with `linkat` and shares `fstatfs` with
td-db-server. Only td-util's `touch` calls `utimensat` through
`touch_path`, with `AT_FDCWD` and zero flags. The editor and its model
never call that wrapper.

## User interface

One process owns one window with a menu row, tab strip, document viewport,
and status row. Tabs show a filename (or Untitled), a dirty marker, and a
close affordance. The viewport owns scrolling and a visible caret and
selection. Menus expose File, Edit, Format, and Help; commands show the
active key profile's shortcuts. A path entry supports Open and Save As
without depending on a desktop file chooser or a portal service.

New, Open, Save, Save As, Close Tab, Quit, Undo, Redo, Cut, Copy, Paste,
Select All, Find, Find Next, Replace, Go To Line, Fill Paragraph, Auto Fill,
and Spelling are the intended basic command set. Keep optional features out
of the document area. Error messages stay visible until dismissed or
superseded by an explicit action. Failure to save must leave the document
dirty and accessible.

Closing a dirty tab or window asks Save / Discard / Cancel. Cancel preserves
the complete session. Explicit discard is the only ordinary close path that
may abandon edits. If saving one tab fails while quitting, quitting stops;
successfully saved tabs stay saved and remaining tabs stay open. A lock is
no close path: td-ui's `Event::Clear` forgets dirty documents without a
permit, for a host that locks (td-pass), and the editor, which has no
lock, never sends it; its confinement test pins that.

Windows-like is the default. `--keys=windows|emacs` selects the profile at
startup and Edit > Key Bindings changes it for the whole window, cancelling
any pending prefix. The two profiles are complete alternatives over the same
commands, not two overlapping global maps. Windows-like bindings include
Ctrl+N/O/S,
Ctrl+Shift+S, Ctrl+W, Ctrl+Tab, Ctrl+Z/Y, Ctrl+X/C/V, Ctrl+A/F/H, F3, and
Shift+F3. Emacs bindings include C-x C-f, C-x C-s, C-x C-w, C-x k,
C-x C-c, C-/, C-space, C-w, M-w, C-y, C-a/e/b/f/p/n, M-b/f,
C-s/r, M-q, and M-x auto-fill-mode. Prefix state is explicit; C-g cancels
prefixes, selections, searches, and dialogs without making an edit. The
bindings above are required for version 1. F7 invokes Check Spelling in
both profiles; Emacs additionally exposes `M-x ispell-buffer`. The M-x prompt
accepts the named editor commands, with completion; it is not an interpreter
or an Emacs Lisp interface. Ctrl+Shift+Tab selects the previous tab in both
profiles. M-q fills the current paragraph and C-l centers the caret's visual
row in the viewport in both profiles, including an embedded mail draft pane.
Common navigation keys and Shift-selection work in both profiles.
F1, or Help > Keys, lists the profile's keys over the window and F12
moves it to the next colour theme; both are the window's, never the
editor's.

Find and Replace use literal, case-sensitive UTF-8 strings, without regular
expressions. Search reports reaching the end before an explicit next search
wraps; Replace All is one undo transaction and skips overlapping matches.
When matches exist, Replace All collapses the selection at document end;
Undo restores its original endpoints. Windows Escape cancels a pending action
without clearing the document selection; Emacs cancellation clears the mark.
Go To Line uses one-based logical lines, independent of soft wrapping. The
status row shows line, display column, line-ending mode, fill mode, key
profile, and spelling status. A missing search match changes no selection.

Text insertion follows keyboard layout translation before command dispatch.
Physical evdev positions must not stand in for letters on arbitrary host
layouts. Shortcut modifiers and text composition are distinct. Focus loss
cancels key repeat and pending key prefixes. Key repeat uses the compositor's
rate and delay with explicit time inputs for deterministic tests.

### Implemented input-controller contract

td-ui's `editor::Controller` owns the document model, key profile/prefix,
mark, drag and per-tab view state. It exposes immutable model/view access
and one typed `Event` dispatcher. `replay::Session` owns a controller rather
than a second key dispatcher. Model commands, translated keys, pointer
press/move/release, scroll, resize, soft-wrap changes, focus and explicit
clock ticks all use this path. File, clipboard, spelling and prompt actions
still return typed requests with the target tab and revision; they are not
completed I/O or visible dialogs. Direct Close refuses dirty documents. No
discard or save acknowledgement is added to replay by this controller.
The controller emits request names of at most 32 bytes
(`td_ui::editor::REQUEST_NAME_BYTES`). This lets an adapter reserve the
whole outcome before delivering a key or pointer event.

Each tab retains its viewport, soft-wrap flag, affinity, desired vertical
column, and metrics cache. Metrics are refreshed when its text revision, wrap
mode or full-cell width change; height-only resizes retain metrics and the
desired column. Edits/nonvertical selection changes reset
affinity to downstream and clear the desired column. Up/Down and Page Up/Down
retain that column across short rows and reveal the caret; Shift variants,
including Shift+Page Up/Down, extend selection. An Emacs mark extends the same
vertical path. Tab switches preserve the tab's origin; scrolling does not move
or reveal the caret. Later keyboard motion/editing reveals it. Resizing clamps
the existing origin without forcing the caret onscreen. These synchronous
scans are bounded by document size, not yet scheduled to an event-loop latency
budget. No per-scalar cache or unbounded event queue is introduced.

The initial headless geometry is 800x600 at scale 1. A decoded Resize must
already have nonzero dimensions; the future Wayland adapter owns zero-axis
configure retention. `Controller::pane` starts a controller for an embedded
document pane instead: line numbers off, laid out over the whole default
surface until the host's first `Event::Frame`, which supplies the pane's
rectangle and the host's surface and replaces the geometry whole as Resize
does for a window (a repeated identical frame is ignored, an invalid one is
refused with the geometry intact). A controller's kind is fixed at
construction: `Resize` on a pane and `Frame` on a window are refused as
unavailable, and an admitted `PromptRows` on a pane, which has no
minibuffer, is ignored (an inadmissible count is still refused first). A
document loaded before the first frame is laid out on the
pane's grid. Pointer coordinates stay the host surface's physical pixels,
so presses inside the rectangle hit the document at its offset and presses
outside it are ignored; the empty status and absent tab rectangles hit
nothing. `Event::ReadOnly` marks a document shown rather than edited: the
model then admits only selection, motion, go-to-line and find (the set a
directory listing admits), an `Edit` of any other command is refused as
unavailable, and a translated key that would edit is ignored input, which
leaves the keymap, a drag in flight, the click sequence and the caret
phase as they were, so a reader's typing is nothing while its cursor keys,
Shift-selection and mark still work. A directory tab keeps its existing
key-path refusal. Marking a document again with its current state is
ignored; a reload keeps the mark; lifting it restores editing with its
history and selection intact. A pane's host loads, selects and closes its
documents through events, so in a pane the keys that would open a new tab
or switch tabs are ignored; the file, clipboard and prompt requests are
still returned for the host to serve or ignore.

Surfaces with no complete document row or column retain
a virtual minimum 1x1 layout for bounded cached state but draw no document
cells and refuse vertical motion. The next usable geometry reflows/clamps
normally. `Controller::scene` supplies the renderer's exact geometry, origin,
wrap mode, affinity, focus and caret visibility.

Pointer coordinates are signed physical surface pixels. Presses in full
document cells use the layout's nearest scalar endpoint, preserving exact
physical-pixel midpoint ties at scales 1–4; Shift-press retains
the previous anchor. A Control-press over a link in a text document opens
it in the browser (td-ui/DESIGN.md, "Following links") and is no press of
the controller's: the native adapter asks the read-only
`Controller::link_at` for the link under the glyph (none under the
status row or a scrollbar) and dispatches only `CancelPointer`, so caret,
selection and drag stay and the next press is a first click; elsewhere
it is a plain press. While Control is held over the surface, the
focused window hands `Controller::hover_link` the pointer where such a
press would follow, none under a menu or a prompt, and the scene
underlines the link `link_at` finds there; the point is not an edit and
moves no controller generation. A change of the underline is the
window's input and redraw change, as other native presentation changes
are, so a remote request fenced on the input generation before it is
refused as stale. Remote control has no Control-press. A drag remains
anchored to its starting tab and byte,
clamps out-of-surface motion to the viewport edges, and ends on release.
There is no drag autoscroll yet. Blank rows below EOF select document end.
Typing, semantic edits, tab/profile changes, effective resize/scroll and focus loss
cancel dragging. Presses outside document cells or tab hit areas are ignored;
menu popups are owned by the native adapter, not this controller. Drawing
and hit testing share `Geometry::tab`,
`tab_close` and `status` rectangles for the hidden-tab slice, close area and
status-overlap precedence on tiny windows. A clamped scroll is ignored without
cancelling a drag.
The close area emits a request for the clicked tab, not necessarily the active
one. Pointer input can precede keyboard focus; only keys require focus.

Focus loss cancels prefixes, mark and drag without changing document selection;
focus gain restarts the caret without cancelling a just-delivered pointer press.
Replay starts focused; the Wayland adapter must supply actual focus events.
Stale commands and other rejected keys preserve prefix/view/model state. This
includes an invalid continuation of an Emacs prefix: Escape/C-g explicitly
cancels it. Direct `Keymap::translate` remains a lower-level decoder; the
controller stages translation until command admission succeeds.

The caller supplies monotonic milliseconds since controller creation, not
system uptime. It must dispatch a current Tick immediately before each timed
input event as well as on timer wakes. Events occur at the last supplied tick;
the controller does not infer time between them. Backward ticks are refused.
The caret is visible for 500 ms, hidden for 500 ms, and hidden when unfocused;
accepted keys and selection/edit actions restart its visible interval. Repeat
scheduling belongs to the seat adapter, not this blink clock.
Every successful command conservatively advances a checked controller generation;
ignored input and ticks that do not change caret visibility do not. Rejected
events do not advance it. This describes controller state only. The native
adapter separately tracks main-surface redraw/submitted/callback generations
under CONTROL.md; do not use the controller counter as a frame fence.

## Document model and file safety

An editor owns stable tab IDs. A document owns UTF-8 text, cursor, selection,
undo history, file association, saved revision, and per-document formatting
settings. Every mutation is a typed command with a single undo transaction.
Tabs retain independent cursors, selections, scroll positions, and histories.
Save acknowledgements carry the exact revision that was written; an edit
made during a save must not be marked saved by its eventual completion.

Version 1 stores text in a contiguous UTF-8 `String` and uses Unicode scalars
as its editing units. Left/Right and Backspace/Delete move or remove one
scalar; selections are half-open byte ranges whose endpoints must be scalar
boundaries. Commands with an invalid boundary fail before changing state.
Each non-tab, non-newline scalar occupies one 8x16 font cell. Tabs advance to
the next eight-column stop; newlines advance the logical line. A combining
mark gets its own cell, a missing or double-width glyph gets the visible
replacement glyph, and all text is laid out left to right. Grapheme editing,
bidi, shaping, wide cells, compose sequences and IME input are outside
version 1. Bytes remain intact even when their visual presentation is limited.

Up/Down move between visual rows, preserving a desired display column clamped
to the target row; a hit inside a tab chooses the nearest endpoint, with
ties before it.
Home/End address logical lines. Page movement uses the current viewport's
visible rows. Soft wrap is on by default and wraps at the last fitting
non-leading space or tab, or at a scalar boundary if there is none; it
inserts no bytes. Layout
produces the single position map used for drawing, selection and hit testing.

The layout library streams visual rows and their scalar-cell intervals from
borrowed validated text; it allocates neither a full-document row index nor a
per-scalar map. `Layout::new` validates at most 16 MiB of normalized text in
linear time. `Layout::for_document` borrows the already-validated model in
constant time; `Viewport::layout` additionally supplies its own wrap width.
The UI uses that viewport constructor so wrap and drawing widths agree.
Geometry is 1..=1,024 columns and 1..=512 rows (the 8,192-pixel axis ceiling
at scale one); the future pixel adapter handles chrome, scale and clipping.
Row scans, position lookup and vertical movement use constant auxiliary
space and linear work in document length. The UI adapter must schedule or
cache that work within its event-loop budget; this library is synchronous.
`metrics()` computes row count and longest-row width, including the final
caret cell, in one linear traversal. Cache metrics by document revision,
wrap mode and column width, not per scroll/hit event. A cloned row iterator
is a resumable checkpoint while its document borrow remains valid. Edits,
mode changes and resize invalidate layout caches; recalculate metrics and
clamp the viewport before reading its origin or drawing. Vertical motion
currently makes up to two linear row scans; this is not a UI latency claim.

All separators are retained. A separator selected as the soft-break point
stays on the preceding row; a nonfitting separator starts the next row.
The last fitting ASCII space/tab after a nonseparator on that visual row
is used only when the next scalar would overflow. Leading whitespace alone
is not a break opportunity: wrap it with subsequent text at a scalar boundary
instead of creating an avoidable whitespace-only row. Exact-width EOF creates
no extra row. A newline ends its row
without occupying a cell, and a final newline creates an empty final row.
Tab stops restart at each visual row. If a tab is wider than an empty row,
it occupies that row alone at its full tab width, clipped by the renderer;
layout always consumes at least one scalar. Other Unicode whitespace is
ordinary one-cell text, not a wrap opportunity.

A soft-wrap byte boundary has upstream (end of previous row) and downstream
(start of next row) affinity. Both represent the same selection byte offset.
Hit testing and vertical motion preserve the chosen visual side; ordinary
byte-only cursor placement uses downstream affinity. The UI adapter must
retain affinity and the desired column per tab, resetting them on nonvertical
motion or edits. Hit testing uses unscaled font pixels and picks the nearest
scalar endpoint, with midpoint ties before the scalar, including tabs.
Vertical/page movement clamps to the first/last row; the desired column is
retained through short rows. Scrolling clamps its first row so a full viewport
is shown when possible. Revealing a caret minimally adjusts the origin;
soft wrap always resets horizontal scrolling to zero.
Resize preserves the origin before clamping to the new layout dimensions;
invalid dimensions fail without changing the viewport. Horizontal scrolling
in unwrapped mode clamps against the longest row plus its final caret cell.
`caret_pixel` places the one-pixel caret at the row's top in unscaled
viewport pixels. In soft-wrap mode an end position at or beyond the visible
width (including an oversized tab) clamps to the last visible pixel column;
its semantic byte/column and affinity do not change. Unwrapped offscreen
carets are not drawn until revealed. The pointer adapter owns y-to-row
translation, integer scaling and chrome offsets; `Row::hit_test` owns x.

Files must be valid UTF-8, optionally starting with one UTF-8 BOM. Reject NUL,
C0 controls other than Tab/LF/CR, DEL, and bare CR. Strip the initial BOM into
a retained flag and normalize CRLF to LF in memory. Accept uniformly LF or
CRLF files; reject mixed line endings without opening an editable tab. New
files and files with no newline use LF. Save restores the original convention
and BOM and adds no final newline. Paste normalizes CRLF to LF and rejects
the same unsupported controls atomically; it cannot change the file's mode.
Repeated initial BOMs are refused on load.
An initial U+FEFF inserted through editing is refused, since it would become
a BOM on reopen; interior U+FEFF remains ordinary text.

Open paths are `OsString`/`PathBuf`; display escaping never changes a path.
`--` terminates options. Opening an already associated file selects its tab
using file device/inode identity. Regular files open as editable text;
directories open as read-only navigation tabs under the contract below.
Devices, sockets and FIFOs are refused. A missing file opens an empty dirty tab
associated with that path; other initial open failures report nonzero status
before the window is created. An interactive open failure keeps existing tabs.

Saving creates a unique same-directory temporary file with exclusive
creation, writes the complete snapshot, syncs it, atomically renames it over
the intended destination, and syncs the parent directory. An unsuccessful
write must not truncate the original. New files start mode 0600.

FAT and exFAT give every file the mount's own mode and ignore a change of
it. A new file or a copy keeps that mode if it adds nothing but owner bits
to the one asked for. Otherwise it is refused while the temporary inode is
still empty, so no byte is written where others could read it. td mounts a
stick for its owner alone with `umask=077` (`td-disks/DESIGN.md`,
"Removable media"): new files and copies are 0700 there and save. On a
stick mounted by hand so that others can read it, a new file and a copy of
a private one are refused.

Existing destinations must be regular files with one hard link, no
setuid/setgid bits, and no listable extended attributes (including extended
ACLs). Preserve their owner, group and permission bits; refuse replacement
if the temporary inode cannot match them, and before a byte is written if
it already shows group or others more than the destination does. Refuse
symlink destinations and offer Save As; reject symlinks
when opening too, so association and later saving use the same rule.
Extended-attribute inspection uses the audited file adapter's size-only
`flistxattr` query; safe `std` alone does not expose it. An unsupported query
refuses saving. Save As to a new path remains available for files whose
metadata is outside this profile, provided the new temporary inode passes
inspection too. Inherited extended ACLs or automatically supplied labels on
that inode are refused, not silently removed.

The agent file tools use the same staging, sync and publication sequence.
For these byte writes the caller supplies the destination metadata observed
before checking its contents. The publisher checks that observation and
write access to the resolved target, and uses the caller’s original path
to recheck a followed symlink before publication. New files use an empty
creation-mode probe for the caller’s umask.

Linux may hide attribute names from the caller's credentials, so an empty
list is not proof that privileged/hidden attributes are absent. The supported
profile is ordinary user text with no such hidden metadata; files depending
on it are outside the replacement guarantee. There is no elevated helper or
attempt to read privileged namespaces. This bounds the original blanket
"no extended attributes" requirement to what this interface can establish.
See the [Linux listing contract](https://man7.org/linux/man-pages/man2/listxattr.2.html).
The filesystem/LSM configuration must permit attribute-free temporary
inodes. A destination directory with inherited extended ACLs, or a host
that automatically labels every new file (for example with SELinux/Smack),
can therefore make all Save/Save As operations unavailable. A supported
destination is required; this is not a claim that every ordinary text file
on every Linux desktop fits the metadata profile.

Before replacing an existing destination, reread and compare its device/inode,
owner/group, mode, link count, length, mtime/ctime and complete bytes against
the last load/save baseline; atime is excluded because reads may change it. A mismatch
opens a conflict prompt with Reload / Save As / Cancel; Reload requires
explicit discard of dirty text. There is no force-overwrite command in
version 1. Save As refuses an existing destination. Publishing a previously
absent path renames the complete temporary inode with `RENAME_NOREPLACE`,
so a concurrently created file is never overwritten. Only where the kernel
answers that it does not know that rename (`EINVAL`, `ENOSYS`) is the inode
hard-linked to its new name instead and the temporary name removed, which
replaces nothing either; a file system with neither is refused. Both paths
sync the parent after publication. File/directory synchronization and the
attribute query must also succeed. There is no weaker filesystem fallback.

The existing-file check followed by rename is not compare-and-swap and
cannot exclude a writer racing between those operations. The file adapter
assumes the destination directory is not being maliciously replaced by
another process with the user's authority. Jail filesystem grants remain
the access-control boundary; editor path checks do not create a second jail.

The save adapter distinguishes failure before replacement from failure to
confirm durability after replacement. Both keep recoverable editor state;
the latter reports that the destination may already contain the new bytes.
Read-only directories and file-only jail grants can prevent atomic save even
when the file itself is writable. Do not silently fall back to truncation.

Version 1 resource ceilings are part of the API:

| Resource | Limit and overflow behavior |
| --- | --- |
| Documents | 64 tabs, 16 MiB encoded bytes per editable file, 64 MiB total live UTF-8 text; refuse the whole open/edit exceeding a limit. |
| Undo/redo | 64 MiB of edit payloads and 4,096 transactions per window; evict oldest complete transactions and any redo states depending on them, never a partial transaction. |
| File I/O | One worker, one in-flight job and eight queued job descriptors; reject additional jobs. Capture one immutable 16 MiB snapshot when a job starts, plus one 16 MiB encoded output at a time. |
| Saved baselines | At most 64 MiB encoded file bytes across tabs, charged separately from live text; refuse an open/save needing more. |
| Clipboard | 1 MiB per transfer; reject an oversized paste atomically. |
| Dictionary | 16 MiB input, 250,000 distinct entries, 64 ASCII letters/apostrophes per entry; reject an oversized or malformed load. |
| Spelling results | 10,000 stored ranges across the window, including a running scan; finish scanning and count additional unknown words, reporting when marks are capped. |
| Frames | 8,192 pixels per axis, 128 MiB per XRGB buffer, three live buffers; defer redraw/resize until a buffer can be retired. |
| Wayland input | 1 MiB keymap, 128 KiB buffered wire bytes, eight pending descriptors; byte/descriptor overflow closes the display connection, an over-limit map disables input. |
| Control | Eight admitted connections, eight queued query/edit jobs, 1 MiB request/response frame, 256 KiB raw text per response page or insertion, five-second whole-request deadline. |
| Control commands (version 1 target) | Sixteen queued typed command descriptors; refuse additional commands. The current subset admits only eight jobs under CONTROL.md's transport contract. |

Undo stores edit deltas and cursor/selection before and after the transaction.
The core uses one contiguous replacement span per transaction, trimming
unchanged scalar prefixes and suffixes. Replace All spanning distant matches
also retains the intervening bytes; its payload remains charged to the same
global budget. Evicting an old undo entry does not invalidate redo from the
current live state; evicting the next redo entry removes its dependent branch.
Each typed scalar, paste, replacement, fill, or delete command is one
transaction; typing coalescing is outside version 1. Content-state IDs are
retained by undo/redo so undoing to a saved state clears dirty status. A
new edit clears that tab's redo branch. Evicted history cannot be recovered,
but eviction never changes live text or the saved-state ID. A
separate monotonically increasing revision changes on every text transition,
including undo/redo, and rejects stale asynchronous/control results. IDs are
checked `u64` counters; exhaustion refuses the operation. Save completion
records the content-state ID of its snapshot, not the then-current state.

An untouched New/Untitled tab is clean; editing makes it dirty, and undoing
back to its initial state makes it clean again. This differs from opening a
missing pathname, which the file coordinator marks dirty at admission.

The first core increment exposes `save_snapshot`/`acknowledge_saved` as the
future file adapter's contract; it stores the saved content-state ID but no
file baseline. Snapshot tokens are bound to the originating editor instance;
another instance cannot acknowledge them even if its tab/state IDs match.
The adapter must serialize saves per tab and acknowledge only
after the captured bytes have been written. The replay wire cannot synthesize
save acknowledgements or discard dirty tabs. Replay EOF ends the in-memory
test session, with no persistence claim. `load` is a replay-only byte-fixture
operation, not filesystem Open. See README for the implemented wire subset.

### Implemented file-transaction adapter

`files::Session` is a synchronous, exclusive worker-owned adapter, with no
model mutation, UI dispatch, environment setting, process spawn or control
endpoint. Its public operations are Open, prepared Reload, Save, Save As,
baseline/path/missing queries, and Forget. File IDs are local to that session,
separate from tab IDs. At most 64 associations and 64 MiB of encoded baselines
are retained.
A local window opens larger regular files read-only. The worker pins the
file and checks its name and stamp around each page read. A page covers
up to 256 newlines or 64 KiB, preserving UTF-8 and CRLF boundaries even
on longer lines. The usual text codec checks each displayed part. The
view retains the page alone, labelled read-only with its position.
Scrolling and Page Up/Down turn pages at the edges. Home and End with
Control reach the ends of the file. Line numbers in the view are local
to the page. F6 seeks a file line using a sparse index of line starts
built during reading, initially every 256 lines and thinned at 4096
checkpoints. Find continues beyond the view with overlapping reads of
at most 64 KiB plus a single-line query, in either direction, stopping
at the file boundary. The existing selection and revision bind each
page request. A stale reply leaves the view unchanged. Edits, Save,
Save As and Reload are refused. Reopen to read a changed file.
Escape, C-g and a close request cancel a scan between blocks. A
cancelled result cannot replace the view. Remote file hosts enforce
the complete-file limit before decoding or admitting an association.

The 16 MiB editable file ceiling is checked before reading, snapshot validation and
publication; complete-file comparison streams through an 8 KiB buffer.
The baseline budget counts retained encoded bytes, not all process memory.
Save also owns the caller's at-most-16-MiB snapshot; validation temporarily
decodes up to another 16 MiB through the shared codec before writing. That
copy deliberately avoids a second codec or trusting caller-supplied bytes.
It is freed before publication. Session debug output exposes only counts,
never paths or document text, and a compile-time test pins `Session: Send`.
Open validates the file codec before association admission. Open, reload
preparation and save errors leave all associations and baselines unchanged.
Forget removes only an
association, never a filesystem object.

Paths retain arbitrary Unix filename bytes and must fit 4096 bytes both
before and after resolving the parent. Empty paths, NUL, and a final slash,
`.` or `..` are refused. Parent components are canonicalized once (ordinary
parent symlinks are allowed); the final component is never canonicalized or
followed. Open uses `O_NOFOLLOW | O_NONBLOCK`, checks regular-file identity
before/after open and metadata before/after reading. This refuses a FIFO
without waiting for a writer. A parent directory handle is retained for
sync, and its pathname's device/inode is checked again before publication.
It does not eliminate the already documented same-authority directory race.

Opening an already associated path or device/inode returns its existing ID
without refreshing the baseline or silently reloading text. A missing path
gets an empty baseline and explicit missing state, not a created file. The
future UI must make that tab dirty and pair each association with exactly
one model tab; untitled Save As can first reserve a missing association.
Save As refuses both existing names and names reserved by another open
association, and changes the association only on fully confirmed success.
Existing baselines retain their opened file handle, preventing inode-number
reuse while the association lives (at most 64 such handles plus 64 parents).

`Session::prepare_reload` rereads the associated stored resolved pathname
using the same regular-file, codec, stable-read and parent/name checks as
Open. It resolves that pathname's parent anew: a replaced directory is an
explicitly requested new location, not the old retained directory. If parent
resolution redirects the stored absolute path elsewhere, preparation refuses
with Conflict; use explicit Open for that different path. A final symlink or
special file is still refused. A candidate matching another live association's
path or retained inode is refused with Exists, never merged into that tab.
A missing destination produces an empty, explicitly missing candidate and
does not create anything. The window connects these file-adapter semantics
through the conflict dialog and revision-bound document admission below.

The returned `files::Reload` exclusively borrows its originating session.
No Open, Save, forget, second preparation or other session mutation can
intervene while it exists. It exposes validated bytes/path/missing state
and a fresh FileId via `file_id`, while retaining the original association
unchanged. Its Debug output contains only IDs, byte count and missing state,
never paths or text.
Dropping the candidate cancels it. Only after the model accepts the candidate
for its still-current, explicitly authorized revision may the coordinator
consume it with `commit`: that replaces the old association under the fresh
ID without further I/O or fallible admission. Old IDs stop resolving. Every
successful preparation consumes an ID, even if cancelled; failed preparation
does not. Exhaustion refuses preparation before filesystem access or any
association mutation.
Commit installs the read snapshot, not a claim that disk stopped changing;
the next ordinary Save still compares the complete adopted baseline.

Preparation admits `retained baseline bytes - old bytes + candidate bytes`
against 64 MiB and retains at most one additional 16-MiB candidate. It works
at the 64-association limit because it replaces one entry rather than adding
a live association. The old baseline and its descriptors remain pinned until
commit or cancellation. Preparation may transiently allocate the codec's
additional at-most-16-MiB decoded validation string and retain one extra
parent and regular-file handle. The worker-to-model handoff copies
one at-most-16-MiB encoded result and decodes it separately; it must not commit
the borrowed candidate when that admission is cancelled, stale or over budget.

The window integration keeps this borrow inside the worker, never returning
it from the one-job executor or sending it to the UI. The worker sends the
candidate's bytes/path/missing flag and fresh ID, then receives the next
ordinary job while retaining the borrow. That job's live association set
names the fresh ID only if model admission succeeded; otherwise it still
names the old ID (or neither if the tab closed). Commit or drop the candidate
before executing that next job. An idle worker already waits for jobs: no
new UI wait or acknowledgement channel is needed. Job-channel disconnection
drops the candidate; the session then exits. At most one candidate remains
retained while idle. A threaded channel oracle exercises both decisions.

Save takes ownership of one encoded, immutable model snapshot. It admits
the replacement baseline budget and validates the bytes before any write.
Unique same-directory names use create-new, mode 0600, a checked process-local
serial and at most 64 collision attempts. The temporary inode receives the
complete bytes, then supported owner/group/mode with readback, then attribute
inspection and file sync. Existing destinations get a second full baseline
comparison immediately before rename. New destinations publish by a rename
that never replaces, or the hard link that stands in for it, so another
creator cannot be overwritten even after the absence check.
Temporary-name removal and parent sync precede metadata/content/name
readback and installation of the new baseline. The published inode has one
link. No truncation fallback or force overwrite exists.

Every failure carries a kind, diagnostic, `publication_attempted`, `published`
and optional residual temporary path. The first flag is set immediately
before invoking rename/link; the second only after the kernel reports
success. A publication syscall error is not claimed to prove no change on a
remote filesystem. Failures after publication retain the old baseline and
must not acknowledge the model snapshot as saved. A subsequent ordinary
Save then conflicts with changed disk state; Reload or Save As is needed.
After a post-publication Save As failure, the old association remains and
the new path may exist; retrying Save As to that name is refused. Open the
published path as a separate association to inspect it, or choose another
Save As name. An error never silently adopts the new path or authorizes
deletion/overwrite of it.
Cleanup checks the temporary name's inode before unlinking, refuses to
remove a replacement object, and reports the exact cleanup path on failure.
An already absent name needs no cleanup and is not reported as a residual.
Other cleanup failures report an unconfirmed residual: existence and
ownership must be checked before manual removal, not inferred from the path.
Abrupt process death can leave a private temporary file; no startup sweep
deletes prefix-matching files.

The synchronous adapter itself does not mutate the model or run a window.
`session.rs` owns its one file worker and tab associations as specified below;
no synchronous document file I/O runs in the Wayland dispatch loop. Resource bounds are
byte/work bounds, not deadlines for a stalled filesystem. Tests use actual
temporary files and explicit stage-failure injection; a model integration
test edits while a snapshot is pending and acknowledges only the written
content state. The scratch-window warning remains unchanged.

## Editing another machine's files

`td-editor --remote HOST [FILE...]` opens a window here on HOST's files. The
window, its text, undo, clipboard, spelling and dictionary are this machine's;
FILE and every path entered name HOST's files, and a relative one starts from
the account's home there. One window has one machine, named in its title, so
a person can tell where a save lands and no tab's meaning depends on another's.
A dictionary path is still this machine's, and Tab completes it here: it is the
window's, not a document.

`ssh HOST td-editor --file-host` is started for the connection, over
`td-remote` (`td-remote/DESIGN.md`), which owns the argument rules, the
handshake and the framing. `--remote-program` names a program a non-interactive
`PATH` does not reach. HOST needs a td-editor of the same protocol version; a
mismatch is refused, naming both. Its protocol is `remote::OPTIONS`: bump the
version when a job or completion's encoding changes.

**The host is the local worker.** `--file-host` feeds decoded jobs to the same
`session::worker` a local window runs, so every rule of the file adapter above
(no-follow opens, baselines, publication, conflicts, the reload borrow) runs
beside the file, unchanged, on one connection; a rename whose confirmation failed
is judged by bytes on the next one. There is no second implementation and no generic
remote read or write that would split a save's check from its publication. A
network filesystem would meet this section's own refusals: no-replace
publication, attribute listing and parent synchronization are required of the
filesystem. The host holds no state past its connection and starts no daemon.

Observations are values, not handles: a directory listing's stamps and parent
identity cross to the window and come back in a rename, copy or delete, to be
judged there against the file as it then is. The same goes for a keep set, so
closing a tab forgets its association there at the next job, and a reload's
candidate is committed or dropped by the next job's keep set exactly as locally.
Path completion is its own stream, so a 16 MiB save does not hold up a Tab.

**The far side is another machine.** A decoded listing is held to a local one's
bounds, and each name to what a directory can hold, because the window joins it
to a path it sends back; listing text and titles are made here from those values.
A file's bytes are at most `MAX_FILE_BYTES`, and a job or completion that does
not parse is refused whole. A sentence from there reaches a notice with its
control characters replaced. None of this is a security boundary for the file
contents: the person chose to open them. It keeps a bad peer to failed requests.

**A lost connection.** The window never blocks on it: every wait is on the file
worker or the completion worker, including ssh's passphrase prompts, except at
startup, when a host that cannot be reached is an error before a window opens.
The connection is made again at the next job, never in the background.

`td-remote` distinguishes what the person is told:

- nothing was sent: `Cannot reach HOST … Nothing was sent. Text remains unsaved.`;
- a save sent and unanswered: the same unconfirmed outcome a worker loss is (`The
  write may have reached disk`). The model is not told saved, and from then until
  a save is confirmed no state of that document reads as saved, undoing back to
  the last confirmed one included: the disk may hold the text undone. A local save
  that failed having attempted publication, and a worker lost with a save in hand,
  are the same outcome;
- a Save As sent and unanswered: `The new file may have been written`, since saving
  to that name again is refused if it landed. The old file is as it was, so its
  saved state stands;
- a rename, copy, delete or new directory sent and unanswered: `It may have taken
  effect; use g to refresh`;
- an answer that cannot be read, one to a save that says it saved something else
  or is no answer to a save, or one to a rename that names another file: the same
  sentences, saying so.
  The job may have run and what the host now holds is unknown, so the connection is
  given up and the next job judges every file on a new one.

A new host has lost every file ID and baseline, so the window's worker keeps its
own: the IDs the window sees, translated at each job, and each file's baseline
(bounded with the host's, since it held them first). Before the first job on a
new connection it opens every file again, so that the host's guards for an open
file take it up, and judges what it finds.

- The same file at the same path, with the same bytes and missing state: the file
  carries on.
- The bytes of a save that was left unanswered: it landed. They become the baseline,
  and saving again succeeds; the model was not told saved, so the person sees this
  as one more save.
- Anything else: the file is **stale**. A path that now leads somewhere else, the
  parent having become a link, is included, because a local save would refuse that
  too; so is an answer naming a file another tab holds, and a read failure.

A stale file stays so across every later connection, whatever it comes to hold,
until Reload or Save As replaces it: being equal again later does not show nobody
else wrote it. A Save meets the ordinary conflict dialog, with nothing sent; Reload
reads what is there now, and is refused if that path now leads elsewhere or to
another tab's file; Save As writes a new file; Open selects the existing tab without
replacing its text. Its host association stands where the host could make one, so
deleting it, renaming onto it or saving another tab over a path it reserves is
refused as for any open file. Where the host could not, the window's worker refuses
the deletion or rename itself and a new directory at or above it, and has the host
refuse another tab's Save As, copy or rename onto it, by the job's reserved list,
however the name is spelled; a Save As is also refused where that path now leads.
The tab's own Save As may write its path, as a local window's may, unless another
tab's recorded path now leads there too. A rename of what is no longer the directory above an open path is
refused, in every window, since it would move that path without its file. So no Save
As, copy or rename gives two file tabs one recorded path. Two names may still come to
lead to one file, through a link made on the far side: the tab whose name no longer
leads where it was opened stays stale, and its Reload is refused if the file is
another tab's.

Comparing bytes rather than stamps means a file merely touched while disconnected
carries on. Before publication the new host's own full comparison still runs, against
what it read when it reopened the file. So a write between that reopening and a save
is caught as locally; a write and its reversal while disconnected, which restores
identical bytes, is not seen, as it would not be by a local baseline comparison. Only
the window's bytes are at risk, and those it still has.

A job in hand when the window goes runs to its end, since a save publishes whole
or not at all and a host killed instead could leave its temporary behind. The host
exits once the file worker has finished. So two hosts can be alive for a moment. A
save an old host publishes after a new one reopened the file reads there as another
writer's change, a conflict over the person's own bytes, which Reload settles. It is
the same not-compare-and-swap window the local adapter names: a publication between
a host's recheck and its rename is not seen.

A far program that hangs with its connection alive, on a stuck filesystem or in a
startup file that never writes the magic, holds the job pending as a hung local disk
would: Save is refused as busy and closing waits. Killing the `ssh` child ends the
link, and the job reports as lost. ssh's keepalives end a dead connection by themselves.

The link keeps at most one unread message per stream, so a far side can make the
window hold at most 68 MiB beyond what it asked for, two streams of one whole and one
partial message of 17 MiB. One sending more than was asked ends the link.

Out of scope: several machines in one window; a local file and a remote file in
one window; watching a remote file for changes, which a local window does not do
either; and compressing or sending deltas of a file. ssh may compress if
configured.

## Isolated file-worker test build

The non-default `test-file-barrier` Cargo feature is for test binaries only.
Normal builds contain neither the barrier module nor its worker calls and
never read `TD_EDITOR_TEST_FILE_BARRIER` or `TD_EDITOR_TEST_QUEUE_BARRIER`.
An ignored native test verifies that the normal binary ignores both
variables even when they name no socket.
There is no barrier command in the editor control protocol and no new
filesystem authority, production startup option, syscall or dependency.

In the explicit feature build, an unset variable leaves scheduling ordinary.
When set, it names a fixture-owned Unix listener. The file worker connects
once and exchanges `td-file-v1 N KIND\n` / `continue N\n` before each job's
I/O, including initial Open and Dictionary. KIND is `open`, `dictionary`,
`reload`, `rename`, `delete`, `mkdir`, `copy` or `save`; Save As shares `save`.
N starts at 1 and is checked for exhaustion. The channel carries no path,
document bytes or model authority.
The fixture automatically continues startup and unrelated jobs and may hold
one selected job. A Save checkpoint occurs after immutable snapshot handoff;
it cannot prove queued-before-handoff rejection. A Reload checkpoint precedes
the candidate read; cancellation does not cancel the worker operation, but
its eventual result must not replace text or adopt the candidate baseline.

The fixture listener keeps an idle connection between requests: a read
timeout with zero frame bytes does not reset the sequence or armed job.
A partial frame still fails on timeout, EOF or malformed framing. Teardown
signals the listener to stop accepting and shuts down its retained socket
clone to wake an idle read; dropping the release sender wakes a held
request. Socket publication checks the stop flag under the same lock as
shutdown, and a worker-local guard removes the clone on exit or panic.
Short-timeout fixture tests cover idle reuse and partial-frame refusal.
The normal ten-second timeout is used to check live-peer shutdown within
two seconds and drop before accept.

Each exchange has a ten-second total write/read budget. A reply ends at its
newline: bytes after a valid reply belong to the next exchange, whose
validation cannot retroactively revoke an already released job. EOF before
the expected newline, malformed or stale current replies, exhaustion and
timeout terminate the worker before that job's I/O; no timeout releases it.
This trusted scheduling channel does not authenticate when replies were sent.
Fixture startup, including
the ordinary blocking Unix connect, is bounded by the parent test's child
deadline and teardown. Only the worker waits; the UI/control loop continues.
Tests require held/busy state, cancellation and subsequent edits within four
seconds before release, excluding barrier timeout as a false explanation.

The native gate runs the ordinary suite first, then builds/tests the named
feature in a fresh, separately owned target directory. It runs feature
library tests, non-vacuous `native_compositor::fixture::` cases and strict
all-target feature Clippy. It never replaces the ordinary editor binary.
The cases prove cancelled Reload retains later edits and its old baseline,
and cancelled close-Save still writes the handed-off snapshot while newer
edits stay dirty. Exact disk, tab/text, historical job and correlated pixel
checks precede ordinary explicit save/teardown.

A Rename checkpoint precedes filesystem mutation. Its native case holds
rename with two directory views open, selects an already dirty file and
edits it again before release, within the four-second held-state budget.
After release, both listings refresh without changing the active tab,
correlated pixels still show the newer edit, and a subsequent Save writes
the renamed path without recreating the old name.

Direct remote Save and Save As cases also hold an admitted snapshot before
I/O. The submitting peer never reads its reply and closes only after the
worker hold receipt proves admission. The fixture does not retry that
ambiguous request; state discovers the one pending job. While held, another
Save, Save As, Open and Close refuse without allocating jobs or dialogs.
Edits and a newly active dirty tab remain usable. All held-state evidence
finishes within four seconds measured before submission. After release,
the historical job still names its original tab/revision; exact disk bytes
match the earlier snapshot, both tabs retain their later dirty states, and
a correlated capture still shows the newly active tab. A subsequent plain
Save proves the association belongs to the original tab, including after
Save As. This is lost-client-reply and post-handoff isolation evidence, not
a pre-admission cancellation or kernel-stalled-I/O oracle. The separate
queued-before-handoff cases below cover that earlier Save boundary.

A separate Save As race starts with an absent destination, holds the
captured snapshot, then creates that destination with external bytes before
releasing the worker. The job must fail without overwriting either file,
marking later edits saved, adopting the destination or opening a Reload
dialog. Exact dirty text and correlated pixels remain available. A plain
Save then writes the later draft to its original path while the contested
destination remains intact. This orders creation before worker I/O; it is
not a race injection inside filesystem publication itself.

A feature-only disconnect case closes the held barrier peer without a
release, after proving later edits are usable within the four-second
budget. The historical unavailable error and cleared busy slot must also
be observed within four seconds measured before Save submission, excluding
barrier timeout as the cause. Disk bytes remain unchanged and later text
stays dirty, checked alongside correlated pixels.
A subsequent Save also reaches a terminal error without writing or remaining
pending; further edits, their rendered text and explicit close-discard still
work. This does not prove that no worker restart was attempted. It proves
the test barrier's pre-I/O fail-closed behavior, not that
arbitrary worker death after publication leaves the destination unchanged.

The same non-default feature optionally reads `TD_EDITOR_TEST_QUEUE_BARRIER`.
It names a second fixture listener using the same framed line exchange,
with kind `queued-save` and its own checked sequence. A separate helper
thread owns that socket; one-slot request/reply channels are the UI's only
access. Queued Save admission reserves the ordinary global file slot. The
gate independently retains an in-flight flag until its reply is polled.
Admission requests a checkpoint without capturing bytes. File polling
returns immediately while the checkpoint is held. Only a valid reply permits
the ordinary revision recheck and snapshot handoff; malformed replies, EOF or
timeout fail the queued job unavailable without a handoff. Other ordinary
file operations continue to use the file worker, not this helper. There
is no automatic reconnect or disabling of a failed queue gate: subsequent
queued saves refuse too. A failed fixture is not a recovery command. There
is no production control command or extra authority. Helper startup/connect
and process teardown have the same parent-fixture bounds as the file barrier;
each exchange has the same ten-second deadline, never an automatic release.

Native Save and Save As cases hold this queued checkpoint, edit and Undo,
then release it. Even though bytes again match the submitted revision,
the newer revision must produce a historical stale-revision outcome without
writing, clearing dirty state or opening a dialog. Held-state evidence
finishes within four seconds of submission. Exact disk bytes, missing
Save As destination, dirty text and correlated pixels pin the result.
A subsequent plain Save proves the slot and original association remain
usable. These cases complement the worker's post-handoff snapshot tests.

## Line-number display

Line numbers are on by default, a window-wide view preference shared by all
tabs for the lifetime of the process. Format > Line Numbers toggles it in
either key profile; `display-line-numbers-mode` is the named command. No
preference persistence or startup flag is implemented in this increment.
Native control and replay accept `set-line-numbers TAB REVISION 0|1` for the
active revision-checked tab, and state reports `line-numbers=0|1`.

The gutter numbers one-based logical lines, including the empty final line
after a newline. A soft-wrapped continuation has no repeated number, even
when it is the first visible row. The gutter stays fixed during horizontal
scrolling. Its width is the active document's decimal line-count width,
with at least two digit cells plus one blank separator cell. Numbers are
right-aligned medium-weight Unifont in muted warm gray on the paper color.
The ordinary left margin remains eight unscaled pixels. Gutter and text
have disjoint clips, including for partial repaints and tiny windows.

Text layout, caret, wrapping, horizontal scrolling and pointer hit testing
all use the remaining document rectangle. Gutter presses do not select
text; an existing drag into the gutter clamps at the text edge. Toggling
cancels pending input and reflows/reveals the active caret without changing
text, selection, revision, dirty state, spelling marks or history. Repeating
the current setting is a controller no-op; native admission retains its
usual input-cancellation/redraw semantics. Switching tabs or crossing a
decimal digit boundary can change the shared viewport width. Counts are
cached by active tab identity and text revision, not rescanned on scrolling.
When the gutter is disabled, edits do not scan for a new line count.

## Paragraph filling

Auto Fill and Fill Paragraph insert real line breaks; soft wrapping only
changes display. Auto Fill is off by default, per document. The fill column
defaults to 72 and accepts integers from 20 through 240. Columns follow the
scalar-cell and eight-column tab rules above. An overlong word stays intact.

A line's fill prefix is its leading spaces/tabs followed by any run of mail
quote markers, each a `>` with the spaces/tabs after it, so `> `, `> > `
and `  >> ` are prefixes. A paragraph is the maximal run of nonblank logical
lines with exactly the same fill prefix bytes: a quote, a deeper quote and
the unquoted reply beneath them are separate paragraphs. A blank line
contains only its fill prefix, so `>` and `> ` separate quoted paragraphs.
The caret selects its current logical line; on a blank line Fill Paragraph
does nothing. There is no special list, source comment or Markdown syntax
beyond the `>` marker: other non-whitespace prefix characters are ordinary
words. Auto Fill remains off unless explicitly enabled, including for `.eml`
files.

Fill removes the shared fill prefix from every line for word splitting,
treats runs of ASCII space/tab/newline as separators, and joins words with
one ASCII space. It greedily places each whole word on the current line if
its ending column is at most the fill column; otherwise it starts a line
with the original fill prefix. The first word always fits by itself, even
when it exceeds the column. A word beginning with `>` never starts a wrapped
line, where it would read as a quote marker: it stays on the line before,
even past the column. Trailing horizontal whitespace is removed; the
paragraph's final newline and surrounding blank lines are preserved exactly.
A selection does not change which paragraph is filled. Repeating Fill is
byte-idempotent.

Reflow records the original-to-new offset of each preserved word scalar.
Cursor and both selection endpoints inside words follow those scalars;
endpoints in collapsed separators go before the next word, or after the last
word when there is no next word. Endpoints in the fill prefix clamp to the
same prefix offset on the first output line. Endpoints outside the replacement
shift by its byte-length delta. Filling is one undo transaction restoring
the exact original bytes and selection; a no-op creates no history entry.

Auto Fill runs only after a typed ASCII space or Tab, never after paste,
remote text insertion, file loading, or an automatic replacement. It waits
until the caret's column exceeds the fill column, even if untouched text to
its right makes the logical line longer. It greedily finds the first break
at or before the caret, and makes at most one wrap per typed separator.
Unlike Fill Paragraph, retain horizontal whitespace, replacing only the
final space/tab before a wrapped word with newline plus the line's fill
prefix, so a wrapped quoted line stays quoted; a line holding only its fill
prefix never wraps, and a word beginning with `>` is never wrapped. Extra
separators remain as trailing whitespace on the preceding line; trailing
whitespace may exceed the fill column. Retain the trailing typed separator
so typing the next word remains separated. An interior typed separator
remains a separator or becomes a line break, never a collapsed no-op. Do
not pull text from the next logical line. The inserted separator and any
resulting wrap form one transaction. A limit failure refuses that entire
typing transaction.

## On-demand spelling

Check Spelling scans the entire active document only when explicitly invoked
from Format > Check Spelling, F7, `M-x ispell-buffer`, or the control API.
There is no spelling mode, idle timer, check-on-save, or checking while the
user types. Unknown words receive an underline and appear in a navigable
results list after the scan completes. Next/Previous Misspelling select the
corresponding range; correction is ordinary text editing. Automatic
suggestions and replacement dictionaries are outside version 1.

The scan uses the current tab/revision and dictionary generation and runs in
chunks of at most 4,096 scalars per event-loop turn. Results publish together
at completion, never partially while scanning. A text edit cancels an active
scan, removes that tab's existing marks, and sets Spelling: not checked.
Cursor motion, scrolling, switching tabs and saving do not invalidate marks.
Undo is a text edit for this purpose. Changing the dictionary cancels scans
and clears marks in all tabs. Starting a second check cancels the old scan;
Escape/C-g cancels a scan and leaves the document unchanged. At most one scan
is active per window; checking holds no second full-document copy.

Version 1 uses an explicitly selected local English word list supplied by
`--dictionary PATH` or Format > Dictionary. No word list is bundled,
downloaded, or found by probing host directories. No dictionary means
Spelling: no dictionary, and Check Spelling reports that status without
marking words. A malformed replacement dictionary leaves the previous one
selected. No document text leaves the machine.

The dictionary is UTF-8 with optional initial BOM, LF or CRLF records, and
an optional final newline. Blank records are ignored. Each nonblank record
must contain ASCII letters and may contain ASCII apostrophes only between
letters; surrounding whitespace and other bytes are errors. Entries are
folded to ASCII lowercase, deduplicated and held in a sorted vector. An empty
dictionary is refused. Matching
uses binary search. There is no stemming, affix expansion, Unicode
normalization or Hunspell compatibility claim.

Document tokens are maximal runs of Unicode alphanumeric scalars, allowing
ASCII apostrophe or U+2019 between letters. Hyphens and underscores separate
tokens. Only tokens entirely composed of ASCII letters and those internal
apostrophes are checked; normalize U+2019 to ASCII apostrophe and lowercase
ASCII before lookup. Tokens containing digits, non-ASCII letters, or more
than 64 scalars are counted as skipped and never marked wrong. Other marks
and punctuation delimit tokens. This is an English ASCII spelling profile,
not a language detector. The result reports checked, unknown and skipped
counts, its revision, and whether the stored-mark ceiling was reached.

This is scalar tokenization, not Unicode word segmentation. For example,
decomposed `nai` + U+0308 + `ve` produces two checked ASCII fragments, while
precomposed `naïve` is one skipped token. U+00AD soft hyphen and U+200D joiner
also delimit fragments. Those fragments can be marked unknown: version 1
does not normalize equivalent encodings or infer whole words across these
delimiters. Tests pin this consequence of the explicit scalar profile.

There is no writable personal dictionary in version 1. Users edit their
chosen word-list file with the editor and explicitly reload it through the
Dictionary command. Spelling results never change document bytes or history.

### Implemented spelling core

`spelling::Dictionary::parse` validates caller-supplied bytes against the
English word-list contract above. It performs no file lookup or I/O. A
bounded temporary ordered set deduplicates lowercase entries and becomes a
sorted vector for binary lookup. Invalid replacement data cannot mutate an
existing dictionary. Each successful parse has a fresh opaque identity,
including reloading identical bytes; this is the core dictionary-generation
token and prevents old results from silently becoming current again.

`spelling::Scan` borrows text from the specified editor/tab/revision on each
explicit `step`, consuming at most 4,096 scalars. The only token lookahead
is one scalar to decide whether an apostrophe is internal. A token crossing
a step boundary retains at most 64 normalized ASCII bytes; oversized or
unsupported tokens remain one skipped token without unbounded accumulation.
The scan holds no document copy and exposes no partial marks or counts.
`finish` publishes a report only after EOF and a final target/dictionary
check. Empty documents complete on the first step with zero counts.

Each report stores at most 10,000 ordered byte ranges. Scanning continues
past that limit so checked, unknown and skipped counts remain complete;
truncation is true only if an unknown range was omitted. Reports guard both
counts and ranges by editor identity, text revision and dictionary identity.
Edits (including Undo), tab removal and dictionary replacement invalidate
them; cursor motion, tab switching and save acknowledgment do not. A scan
that observes invalidation fails permanently even if supplied its old
dictionary later. Dropping a scan cancels it without changing any document.

`files::read_dictionary` reads the file at an explicitly supplied literal
path. The path is limited to 4,096 bytes. This regular-file reader does not
create a file association, reserve a missing path or retain a saved baseline.
Final-component symlinks and nonregular files are refused. The parent is
canonicalized and pinned; the existing 16 MiB stable-read ceiling bounds
input before parsing. After parsing, the name, parent identity and file stamp
are checked again before returning the dictionary. An observed replacement
or mutation refuses the result without writing anything. These checks are
race detection, not a filesystem snapshot or a guarantee against a writer
changing the file after the final check. No system dictionary search occurs.
This synchronous API belongs on the file worker, not the display loop.

### Implemented native spelling

`--window --dictionary PATH` loads one literal word-list path on the existing
file worker before connecting the display. The option may appear once;
its next argument is always the literal path, including a leading dash.
After `--`, all arguments are document paths. Invalid startup dictionaries
fail startup without writing any file. Format > Dictionary uses the same
keyboard path prompt and worker after startup, without blocking display
dispatch. Remote answers to this path prompt use the same read/parser and
installation, with a global Dictionary job outcome; native Return does not
create a remote job. CONTROL.md defines the prompt ID and job contract.
Dictionary loads share the single pending-file-job admission guard;
they create no editable file association. The old dictionary, marks and scan
remain selected until a successful replacement is delivered. Failure leaves
them intact; success clears all results and cancels any scan, including when
the bytes are identical. Loading never starts a scan. No dictionary search,
download, subprocess or dependency is added. Scratch preview has no file I/O
and disables Dictionary; F7 there reports no dictionary.

F7 and Format > Check Spelling start a check in both profiles. Held-key repeat
does not start or restart work. Admission clears input prefixes, drag/repeat
state and pending Paste. There is one explicit `Scan::step` at the end of
each native event-loop turn, at most 4,096 scalars, with a 1 ms maximum idle
wait while work remains. The ticks before individual events only invalidate
stale state; even a full 256-event batch cannot multiply the scan allowance.
The scan may finish after a tab switch or focus loss; only text revisions,
tab removal, dictionary replacement, a new check or Escape/C-g cancel it.
Escape/C-g cancels an active scan even when also dismissing a menu, search,
path or close dialog; cancellation is window-wide, not only document input.
No partial counts or marks are exposed. Input-event and tick observers prune
stale reports, and rendering independently checks their revision identity.
Undo cannot resurrect old marks. Successful completion does not change text,
selection, dirty state or undo history.

The 10,000 stored-range budget is window-wide. Starting a check discards the
previous report for that tab and cancels the previous scan, retaining other
tabs' reports. Its mark allowance is the remaining budget at that instant;
freed space during the check does not expand that allowance. Even with no
remaining slots it finishes counting all words, reporting `marks capped`.
Completion releases unused vector reservation before retaining its report.
Checking again can use space released by edited or closed tabs. No automatic
eviction of another tab's valid results occurs.

After EOF, status shows unknown/checked/skipped counts and marks are drawn
as a one-scaled-pixel underline in muted brick `0x9c5548`, or paper-colored
over focused selection. Underlines follow the same clipped cell geometry as
text, including wrapping and horizontal scrolling; the glyph rasterizer is
unchanged. Narrow windows clip status rather than resize or wrap the chrome.
Format > Next/Previous Misspelling selects the next stored range after the
selection, or the previous range before it, and reveals it through the shared
controller. Navigation does not wrap and cannot reach unknown words omitted
by the budget; the status reports that truncation. A separate results-list
panel and control queries remain future increments. The named command
prompt below now connects `M-x ispell-buffer` to the same scan request.

## Rendering and reuse

The current compositor and terminal use CPU bitmap rendering into XRGB8888
buffers. GNU Unifont is a font choice, not evidence of GPU acceleration.
`applications/hardware-rendering.md` owns future hardware rendering;
`td-jail` currently refuses `devices=dri`. A client with only
`sockets=wayland` cannot assume a render node or a GPU API. A host
compositor may accelerate its own composition of an editor's
shared-memory buffer without accelerating the editor's rasterization.

The mandatory reference backend rasterizes Unifont into persistent `wl_shm`
buffers. It is the deterministic test backend and the fallback on machines
without usable GPU access; it does not satisfy the GPU-acceleration objective
by itself. Layout emits clipped solid rectangles and bitmap-glyph draws with
integer coordinates, foreground/background colors and scale 1, 2, 3 or 4.
Font scale defaults to 1 and is user-selectable. Each backend consumes those
same operations. No font discovery, subpixel antialiasing or fractional
scaling is part of version 1. The live windows draw their text through
td-ui's pinned outline face fitted to the same grid (td-ui/DESIGN.md,
"The grid fit"), falling back to Unifont; the reference backend, its
oracles and the still-image `--preview` stay on Unifont, and so does a
window started with `TD_UI_FACE=bitmap`, as the native harness starts
it. The fixed medium
bitmap weight below adds one explicitly shaded edge; it does not smooth or
resample the original glyph. A frame uses one scale throughout.

Draw only the visible viewport and damaged chrome; clip every operation to
the current surface. Coalesce redraws behind one outstanding frame callback.
A submitted buffer is immutable until `wl_buffer.release`;
`wl_callback.done` throttles frames and is not permission to reuse a buffer.
On resize, retain old busy buffers within the three-buffer budget and render
only the latest configured size when a slot becomes free. Initial client
size is 800x600 pixels. A zero configure dimension retains that axis's
current size; a dimension outside the resource ceilings closes the connection
with a diagnostic. Rendering failures must not mark any document saved.

### Implemented reference-renderer contract

`editor_render::Scene` borrows the editor and display-only `Label`
values. Labels are not file associations: each names an existing tab,
duplicates are refused, and there are at most 64 labels of at most 4096 UTF-8
bytes each. Missing labels display `Untitled`; dirty tabs prefix `*`. Labels
use whole bitmap cells, truncate without ellipsis and substitute U+FFFD for
control scalars. The caller owns the selected key profile and `View` (scroll
origin, soft wrap, caret affinity, focus and blink visibility). Rendering
never mutates documents or acknowledges a save. Scrolling is measured in
visual rows and columns; soft wrap ignores the horizontal origin. Origins are
admitted up to 16 Mi rows and 128 Mi columns. The adapter must clamp them
with `Viewport` when the document or geometry changes; an admitted origin
beyond the text draws a blank document area.

`Scene::inks` borrows a host's byte ranges of the active document, in
order and not overlapping, each with an ink (`0xRRGGBB`, as `INK` is)
its glyphs are drawn in instead of `INK`. Only glyph ink changes:
backgrounds, the selection's ground, underlines and the caret are drawn
as without it, and a glyph selected while the view is focused keeps the
selection's paper ink, so a selection reads the same over inked text. A
glyph whose bytes lie across a range's edge, or in none, is drawn in
`INK`. The editor's own window passes none; td-review colours a diff's
lines with them.

`Geometry` admits nonzero axes through 8192 and at most 128 MiB of tight
four-byte pixels; those ceilings are td-ui's `raster::Surface`, which
`Geometry::new` constructs and `Geometry::surface` reports. td-ui's `Raster`
additionally validates the supplied byte stride: it must be a multiple of
four, at least width times four, with stride times height at most 128 MiB and
within the borrowed buffer. Validation happens before writes. Pixels are B,
G, R, 0xff bytes; row padding and any trailing allocation bytes are
untouched.

`Geometry::pane` lays the same document view out as a pane of a host's
surface: a non-empty rectangle lying within a surface that meets the
ceilings above. `Geometry::surface` then reports the host's surface, so
`Raster::paint`, which holds a scene to the raster's own surface, paints
the pane from a raster over the host's buffer, and `Geometry::bounds`
reports the rectangle, the clip the host paints it with. A pane has no
bands: no menu bar, minibuffer, tab strip or status row, so `prompt` is an
empty rectangle at the origin whatever prompt rows were requested, `status`
is an empty rectangle at the pane's foot that contains no point, and `tab`,
`tab_close` and `menu` are `None`. The gutter, document, scrollbar tracks
and horizontal scrollbar are the window's rectangles translated to the
pane's origin, with the document starting at the pane's top edge and
running to its foot (less the horizontal scrollbar's rows when enabled).
`Scene::emit` fills the rectangle with paper and paints the document and
its scrollbars, nothing else; a pane's pixels equal a window's
document-region pixels for the same document, view and width, and no byte
outside the rectangle is written, on any side. A notice has no status row
to show in and is dropped. Whether a geometry is a pane is
`Geometry::is_pane`.

The backend accepts only 8x16 fonts and integer scales 1–4. The
font is decoded once by the caller and borrowed; the production face and
parser are td-widgets' shared modules, reached through td-ui.
`--font-license` prints the provenance, COPYING and OFL notices
`td_ui::notices` embeds from the same assets directory, then where the
outline face and its notices ship. The live window's one runtime font
input is the pinned face's regular style, read by td-ui's `pinned_face`
from the image's directory or, run on another host, from the first of the
user's or the host's font directories that holds it (td-ui/DESIGN.md,
"Delivery and trust position"). The source recipe must stage these five
repository-relative inputs, keeping their paths exactly as in the checkout —
the two sources in `td-widgets/src` and the three assets embedded by
`td-ui/src/notices.rs`.

```text
td-widgets/src/font.rs
td-widgets/src/font_data.rs
td-widgets/assets/PROVENANCE
td-widgets/assets/unifont-COPYING
td-widgets/assets/unifont-OFL-1.1.txt
```

The target recipe `td-editor` (`recipes/src/recipes/td-editor.rs`) builds
the crate with cargo on td's Rust toolchain, staging the
`td-editor-model`, `td-calendar`, `td-civil`, `td-ui` and `td-widgets` trees beside it so the calendar
resolves and those five files arrive as the sources above name them,
links the binary fully static and splits its debug companion. The system
image (`recipes/src/recipes/system-x86-64.rs`)
copies the complete recipe output, companion included, into the immutable
root and links `/bin/td-editor` to it, as it does td-photo's; the editor
is run from the terminal or from the launcher's Text Editor card, which
the authority-mode compositor starts through fixed request 08 as the
human, in the account home (td-authd/DESIGN.md). Either way it receives
no authority, socket or credential of its own. Its realized-output check,
`td-editor-test`, requires and asserts the static binary and runs
`--help`, an empty `--replay` and `--font-license` on the target; that
check is the target-artifact coverage
an editor or toolkit edit selects, in place of the former
editor-only host gate exemption.

Chrome dimensions below are logical pixels multiplied by the frame scale
and describe the editor's own window; a pane omits every band and starts
the document at its top edge.
The menu occupies the first 24 pixels, then any active minibuffer, then
the 24-pixel tab strip. The status strip occupies the bottom 24 pixels.
The gutter starts at (8, 48); document text
starts immediately after it, or at (8, 48) when disabled. An active
minibuffer adds its height to tab, gutter and document y coordinates.
Text uses only full 8x16 cells and reserves 24 pixels on its right:
eight pixels of separation, a 12-pixel vertical scrollbar and four pixels
of outer margin. The scrollbar spans the document height and is absent
when no full document row or column fits. It is present for both text and
directory tabs, including when the entire buffer fits (a disabled thumb).
Its thumb is proportional to visible full rows / total visual rows, at
least 24 pixels tall, clipped to leave one logical pixel of travel when
scrolling is possible. Its position is the clamped
first row / maximum first row, rounded down in pixels. Dragging preserves
the grab offset and exact initial row, rounds signed movement to the
nearest visual row (halfway away from zero), and clamps outside the
track. Clicking above/below the thumb scrolls one viewport page, without
hold repeat. It uses chrome for the track, line-number ink for enabled
thumbs and border color for disabled thumbs.

Scrollbar input changes only the viewport, not selection, revision, undo
history or directory activation. A press cancels key prefixes and marks.
Thumb drags use the same tab/revision, focus, geometry and ownership fences
as selection drags, including decoded remote pointer events; track clicks
do not establish a drag. The controller supplies cached layout metrics
to the scene; standalone reference scenes calculate their own.

Unwrapped text and directory tabs also reserve 16 logical pixels above
the status strip for a horizontal scrollbar: four pixels of separation,
then a 12-pixel track spanning the document width. Wrapped tabs reserve
no bottom track. The vertical track and gutter end at the shortened
document bottom; the lower-right corner is inert paper, not a hit target.
Both bars are hidden if no full document row or column fits. A fitting
unwrapped buffer has a disabled horizontal thumb. Horizontal geometry,
page clicks and drag rounding use columns in place of rows, including
the layout's final caret column; both axes share one thumb algorithm.
Horizontal movement does not change vertical origin. Per-tab viewport
heights follow each tab's wrap mode, so switching tabs does not clamp an
inactive unwrapped tab using a wrapped tab's taller document area.
Changing wrap mode cancels a drag and recomputes the usable grid; enabling
wrap also resets horizontal origin. Native scrollbar coordinates use
floor rounding on both axes, including move/release outside the track,
so a stationary subpixel click/release does not move the viewport.
Standalone scene callers opt into the reserved horizontal strip with
`Geometry::with_horizontal_scrollbar(true)` and an unwrapped `View`. The
tabs are td-ui's `chrome::Strip` and the status row its `chrome::Status`
(`td-ui/DESIGN.md`): the tabs with their close mark and the active one kept
in view, and the status line's whole-cell truncation. Tiny
surfaces may have no document cells; the status paints last and wins any
chrome overlap. The default palette is warm #eee8dc paper, #48453f
charcoal ink, #e1dbcf chrome, #b5ada0 borders, #536b73 focused selection
with paper-colored ink, and #c8c4bb unfocused selection with ordinary ink.
It avoids white backgrounds and near-black text, including in the menu,
tabs and status bar. These are td-ui's `raster` palette, `SAND`, the
default of td-ui's fixed themes, not an OS theme lookup or a user-defined
theme. A live window paints in the theme its file names
(`~/.config/td-editor/theme`, td-ui/DESIGN.md "Themes") and F12, td-ui's
theme chord, moves it to the next and keeps it there: the window takes F12
from the keyboard before the editor's own chords, so neither the editor
nor the control socket's keys ever see it, and a modified F12 is the
editor's. F1 is the window's too, the key list over the frame ("Implemented
key list"). Tests, `--preview` and the window preview's in-process cases
paint in `SAND`. The caret is one logical pixel wide; an upstream
soft-wrap caret remains inside the row's right edge.

Every glyph draw carries a `GlyphStyle`: ink, the already-painted background
and `Regular` or `Medium` weight. Scene text uses Medium. Regular paints
exactly the pinned bitmap. Medium also paints an unset pixel whose immediate
left neighbour is set in the original glyph, with RGB channels
`floor((ink + 2 * background) / 3)`. Original set pixels keep their full ink;
the fringe is derived only from original bits, never extended recursively.
It stays inside the same 8x16 cell and scales by the same integer factor,
so spacing, wrapping, hit testing and selection boundaries do not change.
Space remains blank; missing scalars receive the same treatment on the
existing fallback glyph. All writes retain XRGB's 0xff high byte.

This is a synthetic medium presentation, not a new font face or altered
font asset. It adds modest weight without the solid one-pixel expansion
closing Unifont's small counters. Fringe colors use the explicit background,
not sampled buffer bytes: repeated/damaged redraws cannot accumulate weight.
Selected text uses the selection background; active tabs use paper and
inactive tabs, menus and status use chrome. Other transparent-glyph callers
must likewise supply the background they have painted. The compositor's
font decoder, font data and terminal appearance are unchanged.

Selection covers whole scalar cells, including the complete visible tab
span. A selected logical newline paints one trailing cell only where a full
visible cell remains, never a sliver in the unused partial-column space;
soft-wrap boundaries do not invent a newline cell. The renderer emits glyph
operations only for visible cells. It traverses layout to reach the first
visible row, then scans each visible row from its start to reach the
horizontal origin. A selected newline also needs the row's full width. This
is not a random-access row cache: scene construction and seeking may scan
text. `Scene::emit` streams solid fills and transparent glyphs without a
retained operation list; `Scene` implements td-ui's `raster::Composition`,
so td-ui's `Raster` paints it. Each draw carries a signed-origin,
bounded-size clip; `Raster::draw` intersects it with the surface and
primitive before writing. `Raster::paint` refuses a scene laid out for
another surface or scale before writing. A damage rectangle replays the same
scene clipped to that region; the caller owns damage accumulation and
persistent buffer validity. It must repaint newly allocated buffers
completely. Frame callbacks and release events are not implemented by these
APIs.

The headless `--preview` command uses these production APIs with a fixed
800x600, scale-1 two-tab fixture and writes binary P6 PPM to stdout. It does
not inspect files, environment, clocks or displays. Tests pin its complete
byte checksum, compare rasterization to independent pixel-membership and
font-row oracles for both weights, and prove repeated partitioned damage
matches a full repaint at every supported scale and in both focus states.

### GPU access and the Firefox prerequisite

GPU access is implementable in td-jail. The intended grant is `devices=dri`
with a selected `/dev/dri/renderD*` device, in addition to `sockets=wayland`.
Render nodes allow rendering without DRM master or modesetting authority;
the grant must not expose `/dev/dri/card*`, framebuffer or input devices.
The current refusal is policy/implementation state, not a Linux or Wayland
restriction. See the [kernel render-node contract](https://www.kernel.org/doc/html/latest/gpu/drm-uapi.html#render-nodes).

`applications/hardware-rendering.md` is the normative owner of this
system work: the render-node grant, the runtime's GL extension, dmabuf
import, planes, the copy helper and `td-gpu`, with their order under
"Increments". td-editor carries no plan of its own for them.

This path can accelerate Firefox through its foreign runtime's driver stack.
It does not give dependency-free td-editor an OpenGL/Vulkan implementation:
a render node is a driver interface, not a portable bitmap-drawing API.
td-editor must not link or load the foreign runtime's Mesa, which would also
cross td's source-built/foreign-payload boundary. Its GPU producer requires
a td-written graphics implementation consistent with the zero-dependency
requirement. `td-gpu` is the compositor's and is bound to its DRM-master
descriptor, so an editor producer needs its own design, which may reuse
`td-gpu`'s encoders. No general GPU driver or new library
is authorized by this document. Until that design exists, only the
reference renderer is implementable here and GPU editor rendering remains
an explicit unmet objective, not a silently dropped requirement.

Relevant code in `td-compositor/src`, and the terminal files that have since
moved out of it, named from the repository root:

| File | Reuse decision |
| --- | --- |
| `font.rs`, `font_data.rs` | Reuse the checked PSF2 decoder and pinned Unifont face; carry font provenance and license into standalone packaging. |
| `wire.rs` | Reuse the existing framing codec as shared source, including its malformed-input tests. |
| `conn.rs` | Reference for object allocation and descriptor lifetime; the editor's connection is td-ui's `wayland::Connection`, kept separate from this module because it imports td's exact keymap. |
| `td-term/src/app.rs` | Reference for configure/ack, release, resize, clipboard and focus lifecycle over td-ui's client; do not fork the terminal loop into the editor. |
| `td-widgets/src/vt_render.rs` | Reuse bounded glyph drawing and pixel-oracle approach, not terminal `Snapshot`/SGR data structures. |
| `socket.rs` | Reference for explicit socket lifecycle and refusal of live endpoints; editor control must enforce its own path ownership. |
| `keyboard.rs`, `td-vt/src/vt_keys.rs` | Reuse repeat/chord concepts and td test fixtures; terminal escape sequences and the fixed US keymap are not portable editor input. The editor gets the XKB compiler and repeat policy through `td-ui`. |
| `buffer.rs` | Compositor surface-storage and accounting design reference, not an editable text buffer. |
| `ui.rs` | Reference for pure rendering and input models, not a toolkit or the editor's state model. |

Version 1 shared `font.rs`, `font_data.rs` and `wire.rs` through explicit
source-module paths. All three mounts live in `td-widgets`, which keeps
`font_data` private. The shared UI toolkit (`td-ui/DESIGN.md`) reexports
`font` and `wire`. The editor names the toolkit as
the sibling path dependency `td-ui = { path = "../td-ui" }`.
The editor uses td-civil to date directory listings. The crate root
re-exports `td_ui::font` and `td_ui::wire`, so the editor neither copies
those modules nor depends on the compositor binary, and mounts no source of
its own. The keymap compiler, the held-key repeat policy and the pointer
decoder moved there with them and are used as `td_ui::keyboard`,
`td_ui::repeat` and `td_ui::pointer`; the raster primitives, scrollbar
geometry, text-run painter, palette and font notices followed and are used
as `td_ui::raster` and `td_ui::notices`; the Wayland connection (endpoint
resolution, connect, request framing, the received-right FIFO, pool files
and the pointer image's pixels) followed with its syscall module and is
used as `td_ui::wayland`; the client over it (object table, registry,
toplevel surface with its buffers and frame callback, the seat with its
keyboard and pointer, the pointer image's surface and the turn loop)
followed and is used as `td_ui::client`, while `wayland.rs` keeps the
editor's clipboard device, its `App` implementation, its gestures over the
client's devices and the editor state. The document core followed last,
so td-mail and td-news embed it, as the td-pass window (`td-pass/DESIGN.md`)
is to, without depending on this crate: the text bounds, model, keys, layout,
filling, clipboard capture, dialog permits, controller and scene (with
`Geometry` and the `Scene` that implements `td_ui::raster::Composition`)
are `td_ui::editor_text`, `editor_model`, `editor_keys`, `editor_layout`,
`editor_fill`, `editor_clipboard`, `editor_dialog`, `td_ui::editor` and
`editor_render`, and their refusals `td_ui::editor_error::Error`, which
the crate root re-exports as its own `Error`; find's history and its
end-before-wrap admission followed as `td_ui::editor_search`. Their behavior
is unchanged. This crate keeps the window, the file session, the control
socket, replay, event handling for td-editor-model's spelling and
prompt state, and `preview`, the fixed
reference-renderer frame over the shared scene. The source bundle is the td
git checkout; `cargo build --manifest-path td-editor/Cargo.toml` builds the
standalone binary without an installed td system, resolving td-ui offline
from the checkout. The target recipe must stage the td-editor-model, td-ui,
td-calendar and td-civil trees beside this one (the cargo `local_source_trees` shape td-net uses;
a flat direct-rustc staging cannot link a second crate) with the shared
sources and licenses
td-ui and td-widgets mount, and shared-source changes must select editor tests in
affected-checks, which they do through the reader graph. A future move of a
shared file updates staging, check mappings and all consumers atomically.

## Wayland and host compatibility

### Implemented experimental file window

`td-editor --window [--keys=windows|emacs] [--] [FILE...]` opens the file
window. The mode flag `--window` must come first. Following profile options
may precede or follow paths until `--`; dash-prefixed paths
need that delimiter. There are at most 64 literal Unix-byte paths of at most
4096 bytes each. No shell, tilde, variable or stdin expansion is performed.
Initial opens run sequentially on the file worker before connecting Wayland;
any failed initial open exits nonzero without creating a window or writing
files. Duplicate paths/inodes select the existing tab without refreshing its
baseline or replacing edits. With no paths, New creates one clean Untitled
tab. Missing paths create empty dirty tabs without creating a disk file.
Ordinary no-option/filename invocation uses this same experimental window;
GPU integration remains a separate milestone. The in-jail td-mail
acceptance test is moot: td-mail composes in the embedded document view
and its package ships no editor
(`applications/updates.md#the-mail-and-text-editor`).

The file window reuses the preview's transport, input dispatcher and
bitmap renderer, with the window's theme and medium weight. It requires a
v5+ seat advertisement (unlike the presentation-only scratch exception);
absent or unsupported input capability/map still produces a retained-text
warning.
Its title says experimental file window, not NO SAVE. Filename labels are
bounded escaped leaf names; arbitrary Unix bytes passed by CLI are preserved,
not reconstructed from lossy labels. The original two-tab scratch fixture
remains available only through `--window-preview` with no document access.

Windows Ctrl+O/S/Shift+S and Emacs C-x C-f/C-s/C-w request Open/Save/Save As.
Save on an untitled tab opens Save As. The modal path entry, which the
directory tab's name questions share, is td-ui's `EntryModel`: printable
scalars and Space go in at the caret, over a selection; the arrows, Home and
End move, `C-` by words and `S-` selecting; Backspace, Delete and `C-` for
words delete, and Ctrl+A selects all. In the Emacs profile C-a, C-e, C-b,
C-f, M-b and M-f move as in a document. Ctrl+U clears, Return submits and
Escape/C-g cancels. Ctrl+V, C-y in the Emacs profile, pastes the clipboard's
text at the caret without the line end it may close with; text holding a
control character or passing the limit is refused whole and said over the
entry until the next key. The paste belongs to the question that asked:
Return waits for it, and with that question gone it goes nowhere. The
deletion question takes its word typed at the end alone, with no paste. The
current native input profile restricts what can be typed; arbitrary byte
paths can still be opened through argv. Entry is bounded to 4096 UTF-8
bytes, refuses excess input, displays the 160 scalars about its caret, dots
standing for the rest, and passes the full literal path to the worker. Other
commands are consumed, not sent to the document. Prompt input and
confirmation do not auto-repeat.
Cancelling preserves document selection, undo and text. Opening a prompt
clears the previous notice so cancellation does not resurrect stale feedback.
Submission closes the
prompt and displays pending/success/failure; retry starts a fresh prompt.
Interactive prompts reserve a minibuffer above the tabs, shifting the tabs
and document down rather than painting over document rows. Ordinary
non-modal notices use the bottom status row as specified below; routine
feedback does not cover editable text.
When input is unavailable or not synchronized, the prompt instead prefixes
readiness instructions without erasing the entered path.

### Minibuffer layout

Find, Replace, path, numeric, command and close/conflict prompts share a
reserved area between the menu and tabs. Normal prompts request six scaled
16-pixel rows; path completion requests three header/entry/status rows plus
its candidate page, at most fifteen rows total.
Non-ready path prompts keep the six-row baseline for the ordinary entry's
wrapping caption, readiness and save-before-close guidance.
Geometry clamps this area to complete rows after retaining the menu, tab
and status strips. Tiny
windows may have no document cells or only a clipped prompt; nothing paints
over document cells. Physical close/conflict answers require at least
272x168 logical pixels, multiplied by scale, to show all six caption rows.
Remote explicit-answer authority and modal precedence are unchanged.

The controller owns this inset: layout, viewport height, rendering, caret
reveal and hit testing agree. Opening/closing/resizing a prompt recomputes
the view without editing text or changing selection; its origin is retained
unless normal viewport clamping requires a change. Cancelling removes the
inset, not any search/replace changes already explicitly applied. Ordinary
status feedback remains at the bottom and reserves no inset. The caption is
drawn by td-ui's `chrome::Block` (`td-ui/DESIGN.md`), wrapping to the
inset's columns and visiting at most its scalar budget; path lines are
additionally clipped to 72 scaled font columns. Prompt layout changes fence
native input/render generations; read-only queries and refused remote
commands do not synchronize or mutate layout. Control exposes the requested
row count and actual pixel height alongside the reduced viewport dimensions.
Accepted synchronous and pending-job answers synchronize before the next
request, with controller-generation headroom reserved before admission for
both the answer's existing dispatches and its layout change.

### Directory tabs

CLI paths, File > Open and semantic remote Open accept directories as well
as regular/missing files. These entry points add a tab. Directory labels
start with `[dir]`; generated listings are clean and read-only, with no undo
history. The model refuses text/settings mutations and save snapshots,
including control commands. Native menus disable Save/Save As, Cut/Paste,
Replace, text formatting and spelling. Selection, Find, Go To Line and
navigation remain available. Directory views suppress the line-number gutter
and soft wrapping without changing other tabs or the window preference.

Each entry occupies one logical row with a two-character deletion mark
column (`D ` or two spaces), ls-style symbolic type/permissions,
link count, numeric UID/GID, byte size, UTC modification date/time, and an
escaped basename (trailing slash for directories). Types are `d`, `-`, `l`,
`b`, `c`, `p`, `s`, or `?`; permissions include set-ID and sticky `s/S/t/T`.
Each entry uses no-follow metadata: symlinks describe the link, not its
target. ACLs, xattrs, user/group name lookup and symlink target text are not
displayed. Dates use `YYYY-MM-DD HH:MMZ`, including dates before 1970;
years outside 0000..9999 display `????-??-?? ??:??Z` while sorting still
uses the exact signed seconds/nanoseconds. This uses no host timezone or
account database. Names use ASCII
byte escapes for non-ASCII bytes, controls and backslashes. Activation uses
retained literal `OsString` names, never parsed display text. Empty listings
have no activatable row. Final symlinks are not followed on activation, even
with trailing slashes. Parent components may follow links, as for file paths;
explicit `.` and `..` directory paths are supported.

Click or Enter opens a file in a foreground tab while retaining the source
directory tab, including its selection, viewport, sort and deletion marks.
An already-open file selects its existing tab without removing the directory.
Opening a directory reuses the current tab; Shift-click or Shift+Enter
opens it in a new foreground tab instead. Both profiles use these bindings.
`q` closes only the current directory tab through the ordinary close path;
it ignores repeat and pending Emacs prefixes and refuses while file work is
busy. In text buffers `q` remains ordinary text input.
Arrow/Page keys and Emacs movement keys move the caret between
entries. `^` opens the parent in place (root refreshes root); `g` refreshes
the current directory. Activation/refresh do not auto-repeat. Clicks below
the last entry do nothing; directory clicks do not start text drags. Existing
modifier readiness and decoded-input fences remain required. Back/Forward
history, watchers, recursive traversal and background refresh are not
implemented. Deletion is a separate confirmed filesystem action, never an
editable text command against a listing.

Directory > Sort by Name/Size/Modified and Reverse Sort change the cached
listing without filesystem I/O. `s` cycles name, size, modified; `S`
reverses order. Directories remain first in either direction. Default name
sort is ascending raw Unix bytes, including dotfiles; size is largest first,
modified is newest first (nanosecond precision). Equal size/time uses
ascending raw names; reverse reverses that tie-break as well. The menu
checks the current choices; native state also reports them. Sorting requires
an idle file worker, keeps the TabId, replaces the clean read-only listing
at revision + 1 and preserves the selected basename, collapsing selection
to its row start. It resets the viewport and reveals that entry. Revision,
text budgets and both controller dispatch slots are checked before mutation.
In-place directory navigation and refresh retain sort preferences; new
directory tabs start with name order. Sorting does not refresh metadata.
All single-key directory actions ignore auto-repeat and pending Emacs prefixes.

Reads occupy the existing file worker's exclusive slot. Scans admit at most
4096 entries and 1 MiB of raw basename bytes; any read/type error or exceeded
bound refuses the whole result. Input/resolved paths and activated child
paths must fit 4096 bytes. Directory identity is checked before/after the
scan, but this is not an atomic filesystem snapshot or protection against
same-authority pathname races. Entries can become stale immediately; each
activation performs ordinary file/directory admission again. The worker
retains its existing unbounded syscall-duration limitation.
Display expansion is bounded by four bytes per name byte plus 128 bytes
per entry and charged to the model's live-text budget. Each admitted
directory additionally retains at most 1 MiB of raw names and 4096 fixed-size
entry records, with no duplicate listing string, baseline, file handle or
directory iterator after admission.

In-place completion pins editor identity, directory tab and revision. All
decoding, budgets and counters are checked before replacement. Success keeps
the TabId, increments revision, resets selection/viewport and adopts the new
path/type. File views start with ordinary wrap/format defaults. Failed,
stale, closed-origin or over-budget admission leaves existing tabs unchanged.
Directory replacement consumes no new tab slot and works at the 64-tab
ceiling. Opening a new file needs a free slot, but selecting an already-open
file does not. Non-Shift file completions still check the captured source
identity/revision before adding/selecting the file. Existing edits, history,
cursor and saved-file baseline survive. Directories may have separate tabs
for the same path. Replacement cancels held-key repeat even if TabId stays
unchanged. Selecting a different tab while I/O runs does not retarget it.

File > Copy Full File Path copies the directory tab's resolved absolute
path, without an added slash, quotes or newline (root remains `/`). It
uses the same physical activation serial, UTF-8 bound and immutable
clipboard offer as file paths, not the selected entry's pathname.
Control state exposes directory kind, raw path and entry count; text
pages expose escaped rows. Directory > Copy Entry Full Path or `w`
offers the selected row's absolute literal path, without resolving a
symlink target or appending a slash. It does not copy the displayed
metadata or escaped name. Empty directories, non-UTF-8 paths, stale
tab/revision and missing physical clipboard authority refuse without
replacing the previous offer. The path is a cached pathname, not a
promise that the entry still exists. Both profiles share this action.
Decoded input cannot manufacture the physical serial; selected raw paths
for the active directory are available through read-only directory-entry
state. Only one selected path is emitted, retaining the one-MiB
state-frame bound even with 64 maximum-length directory paths. Open jobs
and fenced decoded input use the same navigation/worker path as physical
input, with no filesystem mutation shortcut.

#### Rename

`R` in either profile or Directory > Rename / Move opens a
revision-bound minibuffer for the selected entry. It retains that
snapshot's literal name, parent device/inode and full no-follow metadata
observation, not parsed display text or a later caret position. Enter
submits a destination filename; Escape/C-g cancels before submission.
C-u clears. Copy and Rename / Move accept absolute paths or paths
relative to the captured directory tab, not the process working
directory. Existing parents are canonicalized on the worker, but the
final name is literal. No shell or tilde expansion occurs. NUL, empty
names, trailing slash and final dot/dot-dot refuse. Supply the new
filename explicitly: a directory path is not shorthand for keeping the
old basename. Tab completes paths using the captured parent and the same
bounded, fenced listing as Open. A non-UTF-8 parent cannot be completed
in the native text prompt; literal basename entry still works. Remote
`dialog-answer ... path HEX` supports literal OS bytes throughout the
path, including non-UTF-8 components, under the same `path-rename`
authority. Both physical and remote submission create a historical
`rename` job. Submission is final: there is no cancellation or rollback
after admission.

Before native admission, an invalid destination or busy file worker
retains the entered path and original prompt identity for retry, as for
Copy. Semantic answers retain their consume-once terminal-error job
contract.

The exclusive file worker re-resolves and checks the observed parent,
opens the source with safe std `O_PATH | O_NOFOLLOW`, and compares
device/inode, mode, owner/group, link count, size and mtime/ctime to the
selected snapshot. Stale observations refuse with a refresh instruction.
Symlinks rename the link itself; directories and other entry types
rename without reading their contents within the same parent. Across
parents only regular files may move, and only on the same filesystem.
Renaming preserves the inode, data and metadata (except normal kernel
ctime/parent changes), so the save replacement profile does not limit
rename. An exactly associated open file must still match its saved
metadata and complete encoded baseline; dirty model text is never
written by rename.

Publication uses the shared td-fs Linux x86-64 `renameat2` (316)
wrapper, with directory descriptors pinned to the opened
source/destination parents and flags fixed to `RENAME_NOREPLACE` (1). No
existing destination is replaced, even when created concurrently.
Existing names reserved by another open file also refuse, including
canonical destinations reserved by directory tabs. Unsupported
kernels/filesystems and cross-filesystem moves refuse; no copy/unlink or
overwriting fallback exists. Parent/name prechecks do not make the
source comparison atomic; the existing same-authority race limitation
applies. Syscall errors retain associations and report publication
attempted; verify both names before retrying, since a remote filesystem
can return an error after performing the rename. No automatic retry or
rollback is performed.

On kernel success, paths and labels for open file and directory tabs at
or beneath the old name follow the new name. Model text, revision, dirty
state, cursor, undo/redo and saved content state are untouched. New
paths must fit 4096 bytes, including descendant tabs, before
publication. Baseline files stay pinned; a directly moved file adopts
its destination parent handle, prepared before publication. Descendants
retain their existing parent handles. The renamed file's baseline ctime
is adopted only after syncing/checking both parents, no-follow
name/metadata readback and complete-byte comparison; descendant-file
baselines are not refreshed. A sync/readback failure still reports a
published rename and updates paths, retaining the old baseline stamp and
an explicit uncertainty bit so later Save refuses until Reload or Save
As, even on coarse-timestamp filesystems. No rename-back is tried. The
job's `complete` means publication succeeded; the notice explicitly
reports any durability/readback warning, not an unchanged-filesystem
claim.

The worker then tries to reread both parents (once if identical).
Matching directory tabs refresh their listing and keep sort choices. A
same-parent rename follows the selected basename. After moving a
selected entry out, the source view selects the adjacent row at the old
position, clamped to the last row (or the empty listing). Destination
views retain their own selected entries. Incidental refresh preserves
the active tab, including when duplicate directory views exist or the
user switches tabs during I/O. One controller operation replaces the
escaped-ASCII listing and caret, restores model focus before any
geometry refresh, and leaves unrelated viewport, Emacs prefix/mark and
drag state untouched. It admits generation, caret boundary and model
counters/budgets before replacement. A failed scan or model admission
does not undo rename: paths remain updated, old listing rows remain
stale, and the notice asks for `g` refresh. Source observations add one
fixed-size metadata stamp per cached entry and one parent identity per
snapshot, still within the 4096-entry cap.

#### Copy file

`C` in either profile or Directory > Copy File opens `path-copy`, a
revision/owner-bound prompt capturing the selected regular file's raw
name, parent identity and no-follow metadata. Link/directory/special
selections refuse. Return submits one destination filename using the
path/completion rules above; Escape/C-g cancels and C-u clears.
Cross-directory and cross-filesystem copies stage in the destination
parent. There is no recursion, overwrite or implicit save. Repeat and
pending Emacs prefixes do not invoke it. Semantic `dialog-answer ...
path HEX` accepts non-UTF-8 names through the same prompt, exclusive
worker and historical `copy` job. Invalid filenames refuse before
reservation checks; open file/directory destinations refuse. Interactive
Return while the worker slot is busy retains the filename and original
prompt identity for retry; it does not refresh stale authority. Invalid
interactive filenames also retain the prompt before job admission.
Semantic answers retain their terminal-error job and consume-once
contract.

The worker rechecks source/parent identity, opens with the existing regular
no-follow/nonblocking adapter and reads at most 16 MiB. Empty and binary
files are copied byte-for-byte, without text decoding. The transient copy
snapshot does not become an association or saved baseline. Reread/compare
the full source bytes and metadata before publication. Reads may update
atime; source bytes/mode and open-tab paths, text, history, dirty state and
baselines are unchanged. Unsaved edits are deliberately not copied.

Preserve ordinary rwx bits with kernel umask applied; strip setuid, setgid
and sticky bits. Ownership/group follow new-file rules; timestamps and
xattrs are not copied. A never-written empty temporary probe observes the
kernel-masked mode and is removed with an identity check. A mode with more
than the source's for group or others refuses Copy there, as "Document
model and file safety" says for FAT and exFAT. A different
mode-0600 temporary inode stages the payload privately; apply the observed
final mode after the complete write. This avoids process-global umask
changes and procfs dependence. The same size-only attribute query now
inspects the already-opened parent before and after probing: a minimal
default ACL can override umask yet leave no access ACL on a child. Any
listable parent attribute or query error refuses Copy. Both inodes require
the existing no-listable-xattr profile: inherited ACLs/automatic labels
refuse without removal or unmasked fallback. Failed probe cleanup reports
its residual path and never proceeds to payload staging.

Publish the complete synced inode through the same no-overwrite
operation as new saves, sync the parent and verify named metadata and
complete bytes. Source/parent checks are not atomic with publication; the
documented same-authority pathname-race boundary applies.
Pre-publication errors may leave cleanup warnings; syscall errors on
remote filesystems remain uncertain. Kernel success is a complete job
even if confirmation/cleanup warns. No target rollback, automatic retry
or association is performed.

The shared post-creation refresh keeps sort choices and unrelated
editing, selects the new entry only when the origin shows the
destination parent, and retains other destination views' selected
basenames. Admitted refresh clears deletion marks; failed refresh leaves
stale rows and asks for `g`, never undoing publication. The held-worker
oracle edits an open source while copying and then saves it, checking
the copy still contains disk bytes, independent selections and retained
views.

Directory tabs are an editor file-discovery surface, not a full file
manager. Copy/Move act on one selected entry; no recursive operations,
transfer queues or batch copy/move are planned here. Native tests cover
both profiles and held-worker tests cover incidental source/destination
refresh while editing.

#### Create directory

`+` in either profile or Directory > New Directory opens `path-mkdir`, a
revision/owner-bound prompt for one literal new basename. It works in empty
listings. Return submits, Escape/C-g cancels, C-u clears; there is no path
completion, shell expansion or recursive creation. Empty, slash-containing,
NUL, dot and dot-dot names refuse. Semantic `dialog-answer ... path HEX`
accepts raw OS bytes, including non-UTF-8 names, through the same prompt and
historical `mkdir` job. Repeat and pending Emacs prefixes do not invoke it.

The prompt captures the displayed directory's resolved path and device/inode
from its cached snapshot. The exclusive worker re-resolves that parent and
checks its identity before creation. Input and resolved paths fit 4096
bytes. Open file associations and directory tabs reserve destination paths,
including descendants. Existing names of any type refuse atomically through
safe std `DirBuilder`, requesting mode 0700 with the caller's umask honored.
There is no overwrite, fallback, retry, cleanup or Undo. No raw syscall or
dependency is added. Path checks are not atomic with mkdir or subsequent
opening: same-authority name/ancestor replacement remains outside the
guarantee, as for other path-based operations.

Kernel success is followed by a no-follow directory open, private-mode
check, node/parent sync, parent identity check and named metadata readback.
Failure after creation retains the directory and reports a confirmation
warning; `complete` means the kernel reported creation, not durable success.
Syscall errors report publication attempted: remote filesystems can perform
an operation and still return an error. A lost worker/reply is uncertain;
inspect the destination before explicitly trying again.

After kernel success, the worker attempts to rescan the parent. Matching
directory tabs retain their sort choices, clear deletion marks on admitted
refresh and preserve the active tab and unrelated editing state. The origin
selects the new entry; duplicate directory views retain their selected
basenames. An unsuccessful scan or model admission leaves the old listing
stale and asks for `g`; it never removes the created directory or masks a
confirmation warning. Closed origin tabs are not recreated.

#### Marked deletion

Both profiles use `d` to mark the selected entry, `u` to unmark it, and `x`
to review the marks. Directory menu items expose the same actions. Mark and
unmark advance one row, capped at the last entry, and replace the clean
listing at revision + 1. At most 64 entries per directory tab may be marked;
sorting retains marks with their raw names and metadata. Refresh, navigation
and successful post-operation rescans clear marks; duplicate tabs have
independent marks. Failed rescan/admission leaves the old listing stale.
These keys ignore repeat and pending Emacs prefixes.

Review captures one immutable ordered batch of no-follow source
observations from the listing, not from confirmation-time disk reads or
display parsing. All names must be unique children of one observed
parent, within 4096 bytes per resolved path. The revision/owner-bound
`path-delete` prompt pages full escaped paths with PageUp/PageDown (also
Tab/Shift-Tab and Down/Up). Each page shows at most two path lines at
the current window's column width. The model streams escaped bytes and retains
only two 64-byte lines while paging. The batch retains at most 64 paths
and fixed-size stamps.
`DELETE` followed by Return explicitly confirms permanent removal, with
no trash or Undo. Empty or other answers do not submit. Escape/C-g
cancels without I/O. Physical confirmation additionally requires 32 path
columns and room for all six prompt rows; a clipped question asks the
user to enlarge the window. Captions fit those 32 columns even for the
maximum escaped batch. Resizing clamps the review page before the next
forward/backward navigation. Semantic confirmation remains independent
of window size and exposes the complete captured batch through the
separate read-only prompt response. Semantic `dialog-answer ... path
44454c455445` confirms the same captured batch; decoded keys cannot
answer a file dialog. There is no cancellation after submission, retry
on disconnect, or rollback.

The file worker refuses a batch containing an associated file pathname,
ancestor, or retained device/inode alias. The coordinator additionally
refuses open directory tabs at or beneath a requested entry. Closing a tab
does not implicitly save or grant deletion: the user must explicitly close
it and submit a new confirmation. Other tabs may still be edited/selected
while the admitted batch runs; no new file job can join the exclusive slot.

In captured order, each removal resolves/checks its parent, opens a safe
std `O_PATH | O_NOFOLLOW` handle and compares the complete cached metadata
stamp and named object immediately before removal. Regular files and links
use safe `std::fs::remove_file`; directories use nonrecursive
`std::fs::remove_dir`, which refuses non-empty directories. Other entry types
refuse. Final links are removed themselves, never followed. This adds no raw
syscall surface. As with existing path-based saves, these checks are not
atomic with removal: same-authority ancestor/name replacement remains outside
the guarantee. No claim is made that an inode comparison is unlink-by-handle.

Removing one hard-link name can change another marked alias's cached
stamp; that alias then refuses and requires a fresh scan and
confirmation. The worker stops at the first refusal, removal error, sync
error or readback uncertainty; remaining entries are unattempted.
Earlier successful removals are counted and never reverted. Each
successful syscall is followed by parent sync/identity check and
no-follow absence readback. A reappearing name is not removed again. A
syscall error can still follow a removal on a remote filesystem, so
diagnostics explicitly require inspection before retrying. The returned
count is successful kernel removals, not a durable atomic-batch claim.
Full success produces a complete `delete` job; partial/failing batches
produce an error job and a counted notice. Attempt status, the captured
entry ordinal and failure reason precede a bounded escaped basename, so
a long path cannot push the diagnostic out of the 512-scalar notice. A
worker disconnect remains uncertain. The parent is rescanned even after
partial completion; matching directory tabs refresh without changing
unrelated focus, views or Emacs input. A failed rescan never undoes
removal or erases its warning.

### Literal path completion

Open, Save As (including close-initiated Save As) and Dictionary entries
support the same completion keys in both profiles. Tab scans the literal
directory prefix, extends to the common UTF-8 prefix and shows matching
names. Tab/Shift+Tab and Down/Up then cycle the sorted results, wrapping at
either end. With a single completed directory ending in slash, another
Tab scans inside it. A completion is of the whole entry and leaves the caret
at its end; a name holding a control character is refused, as the entry holds
none, and opens from its directory's listing. Every key that edits the entry
or moves in it clears the old list; Enter submits the full literal entry
through the ordinary file worker. Completion
never opens, saves, creates or deletes anything by itself. No shell, tilde
or environment expansion is performed; relative paths use the editor's
startup working directory. Dotfiles participate and comparison is literal
case-sensitive UTF-8 order. Symlinks are listed but not followed to decide
whether to append a directory slash; file admission retains its own policy.

One lazily started pure-std worker owns directory scans, using capacity-one
request/reply channels and only one in-flight request. The UI polls at most
every 10ms while a scan is outstanding, never waits or joins. A blocking
filesystem call can delay that worker; cancel drops its result authority,
not the syscall. Further requests while an old scan remains outstanding
refuse visibly and may be retried. No unbounded queue or new worker is
created to evade a stalled filesystem. A checked request counter, current
prompt state and revision-bound owner prevent cancelled, edited-away-and-
back, replaced or stale entries from adopting late results.

Scans visit at most 4096 directory entries and charge at most 1 MiB of raw
basename bytes. They retain every matching UTF-8 path within that scan,
at most 4096 paths of 4096 bytes each (16 MiB of path payload).
There is no separate 128-match cutoff. Any scan error or exceeded bound
refuses the whole result,
never a truncated set that could falsely imply a unique completion.
Non-UTF-8 basenames are omitted with a reported count; argv and semantic
file-control requests still preserve arbitrary OS paths. Listings escape
control characters only for display and keep the literal completion bytes.

Completion feedback uses the reserved minibuffer: action or paused-input
header, tail of entry plus caret, range/count/help, and up to twelve candidate
rows. Let A be the number of complete text rows after the fixed 72-pixel
chrome: page size is clamp(floor(max(A-3,0)/2), 1, 12). Short lists reserve
only their actual candidate count. Resizing changes page size without
changing the selected match. Tab/Shift+Tab and Down/Up cycle as before;
PageDown/PageUp moves by a page and clamps to the last/first match. From an
unselected prefix, PageDown moves from index zero by a page (clamped to the
last match); PageUp selects index zero. Paging changes the entry to
the selected full literal path; Enter still performs the only submission.
The displayed range makes undisplayed matches explicit; no mouse wheel or
pointer activation is added to the keyboard-only path entry. Every line is
clipped to available scaled font columns, capped at 72. The shared modal painter
scales its origin, row/column spacing and clip with glyphs, preventing
overlapping rows at integer scales 2-4. The full literal paths remain
available from prompt-state. Completion has no independent modal or answer
authority. Tests cover bounds, Unicode prefix boundaries, stale/cancelled
results, both key profiles and compositor-correlated pixels for the actual
listing followed by a physical-key open and exact file bytes.

### File worker and path interaction

Path and confirmation dialogs remain keyboard-only for physical interaction;
trusted semantic control answers use their live IDs. Native pointer selection,
tab clicks and scrolling follow the pointer contract below. Menus use the
native menu contract; clipboard uses the data-device contract below.

`session::Session` keeps FileId-to-TabId associations and an opaque model save
token per pending save. One `std::thread::Builder` worker exclusively owns
`files::Session`. There is one file-operation slot in this increment, either
reserved for a queued remote Save or occupied by a submitted job; additional
requests are refused visibly before allocating another snapshot. Version 1's
eight queued descriptors remain future work.
Two capacity-one channels carry jobs/completions; the UI never waits on them
or joins a file operation. Native Save captures its encoded snapshot at
admission; remote Save pins a revision at admission and captures bytes only
after revalidation at the next file poll. It polls completions from the
existing at-most-100ms event-loop wake (at most 10ms with control enabled).
Protocol events, redraw, resize, tab switching and ordinary edits continue
during I/O.
An Open completion that changes the active tab cancels held-key repeat so it
cannot continue typing into the new document. Save completion keeps repeat.
Saves verify the requested tab revision before snapshot creation. Only a
successful transaction dispatches `Event::Saved` with that snapshot's token;
later edits remain dirty. Failures preserve model text, saved state and the
old file association. Publication and cleanup warnings precede long path
diagnostics so bounded notices retain those consequences. A disk conflict
refuses the write and opens the conflict dialog described below. Save As
never replaces an existing or already-associated path.

Open admission and clean tab close update the coordinator's live association
set. Before each job, the worker forgets associations absent from that set,
including a previous Open result rejected by the model's tab/text budget.
Between jobs those unclaimed baselines may remain retained, still charged to
the file adapter's 64-file/64-MiB limits; they are released before any new
admission and when the worker exits. In addition to the retained baseline
budget, a new Open hands one at-most-16-MiB encoded result to the UI; decoding it can
transiently allocate another at-most-16-MiB string before model admission.
Duplicate opens transfer no text, only association metadata.
Save owns one at-most-16-MiB encoded snapshot, with the transaction adapter's
validation/readback scratch as specified in its section. No other queued
snapshot or file result can accumulate.

An ordinary Save's typed Conflict or Exists failure creates a conflict
question for that associated tab's current revision, including when newer
edits arrived during Save. Save As failures do not suggest reloading its old
association. Publication-attempt or residual-cleanup failures retain their
full warning notice instead of opening a question over it; explicitly retry
Save or use Save As after inspecting the warning. No diagnostic substring
determines whether a failure is a disk conflict. A failed close-initiated
Save first cancels the close plan; resolving its conflict never resumes
closing, and the conflict caption states that closing was cancelled.

In either key profile the conflict question offers Ctrl+R Reload, Ctrl+S
Save As to a new path, or Escape/C-g Cancel (revealing the original error).
Reload on dirty text opens a second question: Ctrl+D explicitly discards
that revision's unsaved text and reloads; Escape/C-g cancels the entire
conflict flow. A first-question Ctrl+D does nothing. Repeated keys cannot
request or confirm either action. Each question begins with the stable tab
ID and a shortened filename, uses at most six 32-scalar lines, and requires
the close dialog's minimum dimensions and synchronized input for non-Cancel
answers. Input loss or a smaller window retains the question and replaces
choices with restoration/resize instructions. Window-manager close can
replace an idle conflict question with the ordinary close flow.

Each created conflict also receives a checked nonzero dialog ID from the
same window-local counter as Close. It remains fixed across the Reload
discard/read phases; a later conflict or replacing Close gets a fresh ID.
Counter exhaustion preserves text and the failed Save outcome but does not
create a question. The trusted remote endpoint can answer a live conflict
without physical focus/input/visibility, using its ID, tab and revision.
Remote Reload of dirty text still requires the separate explicit
discard-reload answer; no direct discard or force overwrite is added.
Remote conflict Save As takes an explicit literal OS-byte path and reuses
the queued revision-pinned Save As job without a keyboard path entry.
CONTROL.md pins the exact phases, errors and reply/job formats.

`editor_dialog::Conflict` pins editor identity, tab and revision. Only a
live answer can mint the opaque, single-use `Reload` permit; a dirty permit
additionally requires the second discard answer. The file coordinator checks
the permit before submitting one read job. While reading, the modal consumes
ordinary keys, but protocol handling and redraw continue. Cancel drops the
pending permit, not the read syscall: the eventual result is ignored and
its prepared baseline rejected. The user may edit again after Cancel. A new
close during the pending read is refused like other unrelated I/O. A stale
completion, invalid file, exhausted counter or failed budget admission leaves
text, history, selection, saved state and old file association unchanged.

Remote Reload shares the same permit, submission, prepared-candidate and
replacement path. Its bounded historical job row retains the requested
tab/revision and becomes complete only after model acceptance. Explicit
native or remote cancellation records cancelled immediately, drops the
permit, and leaves the read busy until its ignored result arrives; completion
cannot rewrite that cancelled row. Submission/read/model failures retain
the ordinary diagnostic and coarse unavailable outcome. A remotely accepted
read cannot authorize any later revision or silently resume a failed Close.

Successful `Event::Reload` keeps the same TabId, active-tab choice and that
document's Auto Fill, fill column and soft-wrap preferences. It replaces
text and BOM/line-ending format, sets selection to byte zero, increments
revision and content-state IDs, clears that document's undo/redo history,
and reveals the origin in its viewport. Existing-file text becomes clean;
a missing destination is refused by the file-session coordinator before model
replacement, retaining the old document, history and baseline and directing
the user to Save As. The lower-level model can represent an authorized empty
missing-file replacement, but the native Reload flow never admits one.
Other documents and their history remain unchanged.
Controller generation is admitted before mutation; codec, text budgets and
both model counters are checked before replacement. No replay command can
construct a permit or bypass the live discard question.

Only accepted model replacement changes the UI association to the candidate's
fresh FileId and returned path label. The worker keeps its borrowed candidate
across completion delivery and receives the next ordinary job. It commits
only when that job's live association set contains the fresh ID and excludes
the old one; otherwise it drops the candidate. It resolves this decision
before executing the next job, so a rejected/stale/cancelled Reload still
uses the original conflict baseline on Save. While idle it may retain the
one extra candidate already budgeted above. Disconnection drops it and ends
the worker. There is no second acknowledgement queue or UI-thread wait.

Untitled Save As first probes destination metadata on the worker and refuses
an existing name without reading its contents. A name created between that
probe and reservation can still be read and decoded by the adapter's Open:
its bytes count toward the 64-MiB baseline budget, alongside the submitted
16-MiB snapshot and up to 16 MiB of transient decode scratch. That unclaimed
baseline is released before the next job. No-clobber publication is still
enforced by the transaction, not inferred from the early probe. Reservation
failures identify the destination, not the user's document, as the problem.

Starting tab/window close while an unrelated file job is pending is refused
with a notice; retry after completion. The file window otherwise creates a
revision-bound close dialog, asking about each dirty document, active tab
first, without switching tabs or changing selections/view state. Ctrl+S
saves that document, Ctrl+D approves discarding that document's edits, and
Escape/C-g cancels the whole close request. These modal keys are the same in
both profiles. Repeated keys never confirm a choice. The first caption line
identifies the document by stable tab ID, followed by its escaped leaf name
(or Untitled), shortened to 27 scalars plus an ellipsis when needed. Save and
Discard from physical input require synchronized input and at least 272x168
logical pixels, multiplied by scale: all six caption/control lines then fit.
Smaller windows show a resize instruction and accept only Cancel. Input loss
retains the question
and shows restoration instructions instead of choices. A close-driven path
prompt explicitly says cancellation cancels the whole close request. Any
save refusal or failure explicitly reports that closing was cancelled and
tabs were retained, alongside the file diagnostic.

`editor_dialog::Close` is a display-independent coordinator. Its model
points bind the originating editor, tab IDs and text revisions; another
editor, changed revision, removed tab or a new tab in a window-close request
invalidates the request before any discard. Direct model/replay dirty close
still refuses. Only this coordinator can construct the opaque `Discard`
permit consumed by `Event::Discard`, which rechecks its editor/revision
binding before removing a tab. The controller's generation admission still
precedes mutation. The window's single-threaded dispatcher supplies explicit
choices; there is no wire shortcut for minting a permit. Remote Close
Tab, Quit and Cancel/Discard/Save/path use this coordinator with a checked
window-local dialog ID plus current question tab/revision. A trusted control
client may answer while unfocused, without a synchronized seat/keymap, or
with a clipped prompt: its explicit live-token answer is the authority, not
synthetic physical input. Physical confirmation retains its visibility/input
requirements. This approved remote policy governs Save/path answers too. They
queue the same revision-pinned remote Save jobs; untitled Save first asks for
a literal path with the same dialog ID. CONTROL.md defines refusal, phase,
handoff and shutdown semantics.

Window-close discard approvals are deferred: no tab is removed and no dirty
state is cleared while further decisions remain. Cancel drops the approvals
and retains every tab, its text, selection, view and history. When all dirty
tabs have been saved or explicitly approved for discard, the window exits.
Closing the active tab shows the one after it in the strip, or the one
before it when it was the last.
A tab-close request removes only its own tab after its decision resolves,
exiting if it was the last tab. Completed saves stay saved if later choices
are cancelled or another save fails; all tabs remain open on such a failed
window-close attempt. There is no force-overwrite fallback.

Saving an untitled tab enters the existing Save As path prompt. Cancelling
that prompt cancels closing. An accepted save keeps the close dialog modal
until completion, while protocol events, resize and redraw continue. All
ordinary editing/close actions are consumed in this state. Escape/C-g may
cancel closing while I/O is pending, but does not cancel or undo the write;
editing resumes and the eventual exact-snapshot acknowledgement cannot
auto-close anything or mark newer edits clean. A failed save clears the close
request and exposes its diagnostic. After successful completion the dialog
revalidates every pinned revision and advances to the next unresolved tab.
Repeated window-manager close neither replaces the request nor erases an
entered Save As path. Input-unavailable and unfocused states give readiness
instructions instead of claiming confirmation works. There is no
recovery: abrupt termination or a fatal display error can lose unsaved edits.
A fatal display error during a file job additionally reports that the write
may have published. File syscall duration is not bounded; a stalled filesystem
can keep a job pending and ordinary close refused until the user terminates
the process. Dropping the session disconnects the worker, but cannot cancel a
filesystem call already in progress. No normal close exits with a pending job.

Pure dialog tests pin deferred discard, cancellation, ownership/revision
invalidation and saved-state retention. Fake-compositor file tests exercise
both profiles, Save As cancellation/completion, unrelated-tab retention,
held confirmation rejection, later-save conflicts and cancellation during
I/O followed by new edits. The scratch fixture keeps its explicit no-Save,
whole-window-discard behavior; it cannot exercise filesystem dialogs.

Deterministic channel-driven tests execute the production file jobs with
explicit completion timing, checking edit-during-save, stale requests,
missing/duplicate opens, conflict refusal, no-clobber Save As and rejected
admission cleanup. A real worker test covers startup handoff. Fake-compositor
tests route both profiles through modal paths, pending-close refusal and save
completion, checking actual file bytes and changed SHM pixels. These tests do
not claim the still-required interactive Weston US or the td-jail/td-mail
oracle.
The replay protocol remains filesystem-free and cannot forge save completion.

### Implemented scratch-window adapter

`--window-preview` is an explicit scratch milestone, not the usable-editor
milestone below. It opens one 800x600 scale-1 xdg toplevel and two initially
clean fixture tabs through `editor::Controller` and the reference renderer.
`--window-preview --keys=windows|emacs` selects the profile (Windows default).
The title and fixture say NO SAVE. Typing, selection, visual motion, undo,
tab switching, native pointer input, menus and core commands are connected.
Unavailable commands produce a visible, bounded notice,
retained until Escape/C-g or another explicit notice-producing action.
Non-modal notices replace the bottom status text without changing document
geometry, scrolling, hit testing or pixels. They use the warm chrome and
medium ink, painted by td-ui's `chrome::Status` (`td-ui/DESIGN.md`): one
line of whole font cells with an ellipsis when the message exceeds the
available width or the band's `STATUS_COLUMNS` budget. Control
characters display as spaces. Very narrow windows may show no complete cell.
The retained notice is unchanged by clipping and remains available through
the read-only control `prompt-state` query. Escape/C-g dismisses it and
restores the normal line/column, mode and spelling status; dismissal is never
required to continue editing. No timer silently dismisses an error. Modal
Find/Replace/path/numeric/command and close/conflict questions retain their
reserved minibuffer, precedence and input rules; ordinary status feedback is
not painted while one of these prompts is active.
Notices do not mutate document text. The binary refuses filenames and ordinary
`$EDITOR` invocation.

Closing a clean tab removes it, and closing the last clean tab exits. Dirty
tab close refuses with a notice; there is no tab-discard operation in this
increment. Window-manager close or Emacs Quit exits only if every tab is
clean. Otherwise it cancels repeat and displays a modal, window-wide discard
question. Only a fresh Ctrl+D press discards all and exits; Escape/C-g cancels
and other keys cannot edit. The question explicitly states that Save is
unavailable, rather than offering a nonfunctional Save button. When keyboard
input is unavailable the question instead says confirmation is unavailable,
text is retained, and terminating the process loses it. A pending focus or
modifier snapshot gets a readiness instruction, not an unconditional claim
that Ctrl+D works. No repeated window-manager close silently discards text.
Protocol pings
and resize continue during the question. Process termination, transport
failure and keyboard failure are not recovery mechanisms: scratch text is
memory-only and may be lost. Users must not keep important text here.

The adapter frames requests and events with `td_ui::wire` (the compositor's
`wire.rs`, mounted by td-widgets and never copied) and is td-ui's `client::App`:
`td_ui::client::run` drives the connection, and the client owns the object
table, the toplevel surface, its buffers, the seat with its keyboard and
pointer, and the pointer image; the codec and the client are staged with the
td-ui tree beside the five font/license inputs by the `td-editor` recipe.
This adapter owns display environment access, passing the environment
values it reads to td-ui's `endpoint` explicitly, and the loop's clock is
td-ui's; `files::Session` separately owns document file I/O. The core's
explicit-input contract is unchanged.

The client binds compositor v4, SHM v1 and xdg shell v1, requiring those
minimum versions and capping higher advertisements, binds the seat and
creates its devices, and enforces the registry, object-table, per-turn
message and startup budgets, the disconnects, the buffer rules and the
device rules that `td-ui/DESIGN.md` records under `client`. When the client
reports itself bound without a seat, the editor leaves a presentation-only
window with a notice (the file window refuses to start); this scratch-mode
exception does not weaken the version-1 required-seat contract below. Other
globals are ignored; the data-device manager is the client's. The editor
owns no Wayland objects of its own: its `Object` tag is uninhabited. An
armed repeat shortens the idle wait to its next due time. Caret ticks use
monotonic milliseconds since the loop starts, immediately before each event
and on timer wakes; server timestamps are never compared to this clock,
which the client is handed with each event for the keyboard's repeat timing.

The controller receives complete acknowledged configure sizes: zero axes
retain the previous configured axis even while a frame is outstanding.
Dimensions must fit `Geometry`'s 8192-axis/128 MiB limits. Configure
batches are coalesced before painting; a complete repaint is painted into
the client's reused raster and submitted through `Client::present` behind
at most one frame callback, under the client's three-buffer rule. The
immutable pointer image is the client's 1536-byte ARGB8888 pool, which
the client shows on pointer enter and on ARGB's arrival while the
pointer is inside. This is CPU SHM presentation, not GPU rendering.

Pool files are td-ui's `backing_file`, under the creation rules
`td-ui/DESIGN.md` records. After the first frame, pool space or quota
exhaustion defers redrawing while the file session and unsaved buffers stay
live. td-ui retries the current view once per second. No mmap, host library or persistent font/file
lookup is involved.

The descriptor transport (sendmsg, recvmsg and F_DUPFD_CLOEXEC, one syscall
site and one owned-descriptor adoption site) is td-ui's, recorded as
`unsafe/td-ui.md`, as are the clipboard destination's fcntl status
commands, moved there with the outgoing writer. The file adapter uses
the two td-fs wrappers recorded in `unsafe/td-editor.md` through one
syscall site that adopts no descriptor and changes no transport
authorization. Endpoint resolution, the borrowed
`WAYLAND_SOCKET` and the bounded FIFO that owns every incoming descriptor
are td-ui's `endpoint`, `connect` and `Connection`, under the rules
`td-ui/DESIGN.md` records; the adapter passes the three environment values
it reads and gives the transport exclusive use of the stream. The client
consumes the `wl_keyboard.keymap` and `wl_data_source.send` rights itself,
parked by its loop under its rules until they arrive, and hands the editor a
send's right typed; the editor pops none.

Keymap admission is the client's, under the rules `td-ui/DESIGN.md`
records and `unsafe/td-ui.md` rosters; there is no fallback physical US
translation. The editor acts on the outcome: a refused initial or
replacement map disables input and cancels prefixes and repeat, retaining
all text, and a valid later map restores keyboard access after the
authoritative modifier snapshot. The notice reports waiting until that
snapshot arrives (a focus transition or pressing/releasing a modifier can
provide it); compilation alone is not announced as ready input.
Event-local translation refusals show a notice and ignore that event
without invalidating the map.

The keyboard's state is the client's `Input`, under the repeat policy
`td-ui/DESIGN.md` records. The editor's half: focus loss also clears
prefixes; only a repeatable stroke accepted as a controller change arms
repeat, which requests, prefixes, ignored or rejected strokes do not; the
editor asks for at most one repetition per loop turn, after the turn's
buffered release and focus events, and the timing event carries the
editor's current tick.

Keyboard capability loss, which the client reports, drops what focus and a
map allowed and retains text; reacquisition is the client's fresh object.
Bound-seat removal, which the client reports, also releases the editor's
clipboard and leaves a notice, without disconnecting or silently moving to
another seat. Dynamic new-seat selection and multi-seat editing are
deferred. The clipboard destination owner is separately rostered under this
crate's data-device contract below.

Automated socket tests inspect the actual received pool descriptor and pixels,
exercise fragmented events, ping/close, version/ID limits, both release/callback
orders and resize storms. The opt-in Weston test waits for a callback from the
real compositor after the real reference buffer commit. It proves presentation,
not live keyboard delivery, compositor screenshots, GPU rendering or td-jail
integration. Socket tests separately exercise real keymap transfers through
the client, both profiles' edits/undo and changed raster pixels, map
replacement and rejection, held/focus/modifier/repeat state, and
dirty-window discard/cancel; the keymap reader's own shared-offset and
bad-source oracle is td-ui's.

### Implemented native pointer contract

The bound v5-v7 seat independently supplies a pointer, which the client
creates, releases, decodes and validates under the rules `td-ui/DESIGN.md`
records. When the client reports capability loss, the editor clears its
gesture state and ends the controller drag without changing keyboard focus
or selection. Right/middle/unknown buttons are ignored; only BTN_LEFT
press/move/release is connected. Duplicate presses and unmatched releases do
nothing. Enter never invents a held button; leave cancels dragging and
pending wheel motion without changing keyboard focus.

Mouse input works before keyboard focus. Shift extends selection only when
the compiled map validates the focused, synchronized modifier snapshot and
its declared Shift role is active. Otherwise a press starts a fresh anchor.
Chrome uses floor-rounded signed 24.8 coordinates. Text caret x coordinates
round up within their already-hit region, preserving strict midpoint ties;
occupied-cell identity retains the floor coordinate and y rounds down.
Out-of-surface presses stay outside and drag endpoints clamp through the
controller. Native presentation is still scale 1. Selection, tab switching
and close-mark hit testing use the same controller as headless replay. A tab
close request goes through the revision-bound file close dialog, including
when the clicked tab was not active. Scratch dirty-tab close still refuses.
Accepted pointer actions cancel keyboard repeat. Consecutive left clicks
without Shift in editable text form one controller-owned sequence when their
presses are no more than 500 milliseconds and four scale-adjusted surface
pixels apart. The second click selects the maximal Unicode-alphanumeric word
under the pointer. The third selects the whole logical line, including its
trailing LF when present; soft wrapping does not change that boundary. A
fourth click starts a new sequence. Moving beyond the distance limit while
held or between presses, or cancelling or superseding the gesture, ends the
sequence. No multi-click drag, drag autoscroll, selection clipboard or context
menu is implemented.

Path, close, conflict and pending-Reload modals consume pointer actions:
clicks cannot answer a question, activate obscured tabs or edit text. Starting
one of these flows clears native held-button/wheel state. Cancelling it does
not resume an old drag. The pointer remains visible over the minibuffer.

Motion/buttons are dispatched in wire order; wheel axes accumulate until
wl_pointer.frame. One fixed-size two-axis accumulator accepts at most 256
axis-related events per frame, with no heap event queue. Discrete steps take
precedence over their paired continuous distance and scroll three rows or
columns per notch. A zero discrete value carries no notch and is ignored.
Without discrete steps, signed distance accumulates at
16 surface units per row or eight per column, retaining fractional remainder
between frames. Stop clears that axis's remainder after the frame; a changed
source clears both remainders. Each frame's output clamps to +/-16 Mi cells
before the viewport applies its document limits. Soft wrap disables horizontal
scrolling through the existing controller policy. There is no kinetic scroll.
The first axis event pins the active tab/revision: a changed tab/revision
before frame prevents applying that frame to a different document. Fractional
carry resets when the next frame targets a different tab or revision.

On enter, after ARGB8888 is advertised, the editor asks td-ui's
`Client::show_cursor` for the one code-defined 16x24 charcoal/warm arrow
with that enter's serial and hotspot (0,0), including when ARGB support
arrives after enter; the pool, the surface, the `set_cursor` ordering, the
single release, the reuse of the surface on later enters and what that
reuse relies on are the client's contract in `td-ui/DESIGN.md`. No cursor
theme, font, host library, frame callback, raw syscall or incoming
descriptor consumer is added.

Controller pointer/scroll refusals show a notice instead of being classified
as malformed Wayland transport. Protocol/schema failures still disconnect.

Pure pointer tests cover exact schemas, signed/extreme coordinates, discrete
versus smooth diagonal frames, fractional carry and the event budget. Fake
compositor tests cover pre-focus scalar selection, dragging/leave, Shift
readiness, capability removal/reacquisition, retired events, modal safety,
tab close, frame target binding and cursor requests/descriptor bytes. The
cursor follows the core [Wayland pointer protocol](https://wayland.freedesktop.org/docs/html/apa.html#protocol-spec-wl_pointer).
These are not yet a live hardware pointer or jail integration oracle.

### Implemented native menu contract

File, Edit, Format and Help open with a left-button press on their header.
F10 opens File in both key profiles; F10, Escape or C-g closes an open menu
without changing document selection. Left/Right switches groups and Up/Down
moves among enabled items, wrapping within that group. Return or Space
(the keymap spells an unmodified space `" "`) activates the selected item;
with no menu open Space types a space. Repeated keys never activate or
navigate menus.
Other keys are consumed while open, not interpreted as text or Emacs prefixes.
Opening cancels pending key prefix, Emacs mark, controller drag and native
held/repeat/wheel state, preserving the document and selection. The new
controller CancelInput event performs this reset without a fake focus loss.

File exposes New, Open, Save, Save As, Close Tab, Copy Full File Path and
Quit. Edit exposes Undo,
Redo, Select All and the two key profiles, with clipboard commands enabled
according to the data-device contract below. Format exposes Soft Wrap,
Auto Fill, Fill Paragraph, Fill Column, Check Spelling, Dictionary and
Next/Previous Misspelling under the native spelling contract above. Help
shows an experimental-build About notice, opens the named command prompt
(Command) and, last, the key list (Keys, td-ui's `keys::ITEM`, showing F1
in both profiles; "Implemented key list"). A plus marks the active key profile
or enabled format toggle. Undo/Redo availability reflects the captured
history depth. Scratch mode disables Open/Save/Save As/Dictionary rather
than pretending to persist its text. Only existing bindings are shown:
Windows uses Ctrl+ labels, Emacs uses its C-/M- chord notation, and unbound
items have no shortcut.
Find/Find Next/Find Previous, Replace and Go To Line use the native contracts
below. Help > Command shares the named command prompt below.

Menu actions dispatch the existing controller events, file-path requests and
close coordinators. Keyboard, tab-close marks and menus share one native
close-tab handler. No menu creates a discard or Reload permit, writes files,
marks a snapshot saved or bypasses the pending-I/O guard. Save on Untitled
still enters Save As; Quit/Close still asks about dirty text. Path and
confirmation dialogs take precedence, so F10 and clicks cannot open a menu
through a modal question.

The shared `td_ui::menus::Controller` owns menu navigation, header
switching, selection, geometry and activation admission. The editor
supplies an immutable model of its item IDs, availability, checks and
shortcuts, with the active tab/revision and key profile as the model
revision. When the controller switches headers, the adapter refreshes
application availability, including clipboard transfers completed while
the menu was open. A change of the clipboard selection, an offer
arriving, replaced or withdrawn, refreshes it in place through the
controller's same-shape refresh, keeping the open group and its
highlighted row, so Paste follows the selection; a highlighted Paste
the selection's removal disables loses its highlight, and the menu
stays. That includes the compositor's echo of the editor's own Copy,
which can arrive after a menu opened just after the copy. A pending
Paste is still cancelled, under the data-device contract below. A menu
already stale for its tab, revision or key profile is not refreshed:
its next input dismisses it visibly. Stale header input
cancels the old menu; reopening is a fresh press. Admission rechecks
them and the popup geometry before executing an item; a stale menu
dismisses visibly without issuing the command. File completion
dismisses an open menu before showing its result or switching tabs.
Configure, keyboard map replacement and keyboard-focus loss dismiss
menus; pointer leave also dismisses without altering keyboard focus.
The first press outside a popup only dismisses it; it cannot click
through to text or tabs. Disabled entries do nothing and stay open.
Pointer motion highlights only enabled rows; wheel events are consumed.
Selecting another header switches menus, and selecting the current
header closes it.

The complete set of dismissals: F10, Escape or C-g; an activated item;
a press outside the popup or on its own header; input to a stale menu,
which says so; a refusal (no room, or a controller error), which says
so; Configure; keyboard map replacement; keyboard-focus, keyboard or
seat loss; pointer leave; file completion and a completed paste; the
window's close; any request that opens a prompt, dialog or confirmation
or starts a spelling check or a directory change, from a menu, a key or
the control socket; and the release of the data device with its global
or seat. Nothing else closes an open menu: not a clipboard selection
change, a clipboard transfer finishing, a notice, wheel input or a press
on a disabled entry.

Activation uses a separate press on an item after opening the header;
press-drag-release menu selection is not implemented. Release cannot
activate a row or resume a document drag behind the dismissed popup.

The controller uses `Fit::Complete` and td-ui's `chrome::Panel` under
the menu bar's header (`td-ui/DESIGN.md`): its width, its rows, the
right-edge clamp and its row cap are the toolkit's, and the complete
menu exists only above the status row. A too-small surface refuses to
open the popup and displays an enlargement notice; invisible/clipped
rows can never be activated. A clipped-menu refusal does not reset
pending prefix/mark/drag. A new physical key press still cancels native
repeat before menu admission, as it does for every key. Escape/C-g with
a menu open dismisses both the menu and any underlying notice; F10 only
toggles the menu. Labels are static and bounded, painting and hit tests
are the one panel, and the header geometry is the menu bar's
`chrome::Bar`. Colors remain warm and muted, with dim disabled text and
a highlighted selected row. The core headless preview's closed menu bar
has unchanged pixels.

Pure tests pin panel bounds and row hits at scales 1-4, disabled navigation,
shortcut widths and header mapping. Controller tests pin prefix/mark/drag
cancellation with selection retained. Fake-compositor tests drive physical
F10, mouse menus, disabled/outside/repeated input, profile/format changes,
Save and dirty-close flows, stale targets, resize, late file completion
and selection changes, the own copy's echo among them, refreshing an
open Edit menu without closing it.
Menus do not imply a remote-control socket, GPU or jail milestone.

### Implemented key list

F1, td-ui's `keys::CHORD`, shows the window's keys over the frame in
td-ui's `keys::Overlay` and hides them again, as the widget window does
(td-ui/DESIGN.md "Key list"). The window takes it in the physical
keyboard's key arm after F12, before the editor's chords, so the control
socket's keys and a replay never open, move or close it. Help > Keys
(td-ui's `keys::ITEM`, last in Help, showing F1 in both profiles) opens
it from the pointer or from the menus' keys. It opens only under a
physical key or pointer press's serial, as the clipboard's items do: the
control socket's keys and pointer can reach the item through the menus
but carry no serial, so choosing it there leaves the list closed and
says to press F1. Opening ends a
pointer gesture under way through the ordinary pointer stop, leaving the
document, its selection, a pending Emacs prefix and the mark as they
were, and opens over whatever menu or prompt is showing. While it is
open every key but F12 is the list's: its reading keys scroll it, F1, q,
? and Escape close it, and any other key is kept from the editor, its
menus and its prompts, which hear nothing until it closes; closing it
leaves an open menu or prompt as it was. A held key repeats only while
the list moves; a repeat that does not move it, one held at its end
included, is cancelled. A left-button press closes the list
(`Overlay::press`) and cancels a held key's repeat, and neither the press
nor its release reaches the menu, the prompt or the document; motion
reaches neither the menu nor the document, and wheel rows scroll it,
wherever the pointer is and whatever menu or prompt is under it; columns
are dropped. A configure
lays the list out again for the new surface. It is painted last, after
the scene, the prompt and the menu, in the window's theme; every open,
move and close asks for a frame. `--preview`, the render checks and the
window preview's in-process cases never open it.

The rows come from the menus: one section per menu group, titled as its
header, with each item that has a shortcut in the profile in force, as
`menu::Item::shortcut` shows it, beside `Item::what`, the item's
description, an exhaustive match beside `Item::label` so no item lacks
one; the menu panel keeps the labels. So the list's keys are what the
menus show and cannot drift from them. Help > Keys is left out: its F1
is the window's row that td-ui adds. A group with no other bound item
(Help, in the Windows profile) has no section. The Directory section adds
a listing's keys that no item carries (`s`, `^`, `g`, `q`, and Return
and Shift+Return as each profile spells them); it is shown in a file
window, and first when the active tab is a listing. "Other keys" lists,
in the profile's own spelling, what the window binds outside the menus:
F10, the arrows, cancelling, tab switching, motion, Shift-selection, C-l
and the Control-click that follows a link, and in the Emacs profile the
mark and C-a/C-e, C-b/C-f, C-p/C-n and M-b/M-f. td-ui ends the list with
F1 and F12.

Each profile keeps its menus' spelling (Windows `Ctrl+S`, `Enter`;
Emacs `C-x C-s`, `RET`, `SPC`) rather than td-ui's keymap spelling, so
the tests hold the rows to `keys::check_style`, not `keys::check`:
alternatives are written out whole and joined by an unspaced `/`
(`Ctrl+Home/Ctrl+End`, `C-s/C-r`), every row has a description, and
every title starts with a capital. The list shows each description as a
sentence.

A pure test pins the sections in both profiles: their titles and order,
the menu-derived rows equal to the items' shortcuts and descriptions,
sample rows, the Directory section's place, and no row of F1 or F12.
Another holds every sections variant (both profiles, with and without a
listing, a listing first) to `check_style`, and another pins Help ending
with Keys, its label `keys::ITEM` and shortcut F1, and a description on
every item. Seat
fixture tests pin F1 opening over an open menu with a frame asked for, a
typed letter, Ctrl+A and F10 changing nothing while it is open, `j` and
the wheel scrolling it, a press closing it with the menu left open and
neither press nor release reaching the menu or the document,
F12 still moving the theme, Escape closing the list alone with
the menu left open, the editor hearing keys again after it, the Emacs
profile's spelling, the panel's title bar painted over the frame, a
configure laying the lines out again, and closing painting the frame as
it was. Another pins the repeat: a held `j` moving the list on each
repeat with the document unchanged, a held key the list only keeps
arming no repeat, and End or `j` held at the list's end cancelled on
its first repeat; and another a `j` held under the closing press
repeating nothing into the document, and a press closing the list over
the Go To Line prompt with the prompt left open. Help > Keys opening the
list, chosen by the pointer and from F10 with Right, Down and Return, in
both profiles, is pinned, and the control socket's F1, its keys choosing
Help > Keys and its pointer pressing it all leaving the list closed.
Space choosing File > New from F10 in both profiles,
and typing a space with no menu open, is pinned too.

### Implemented clipboard admission prerequisite

File > Copy Full File Path offers the active tab's associated absolute path
as literal UTF-8 clipboard text, without quotes, shell escaping or an added
newline. It needs no document selection and does not edit, mark saved or
change undo history. Untitled/scratch tabs disable the item. Non-UTF-8 paths
refuse with feedback, preserving the previous clipboard source rather than
substituting a lossy display name. Opened missing-file tabs have their intended
absolute path even before Save; successful Save As updates the cached path,
while a failed Save As leaves the original association. No filesystem read
runs on menu activation: the file worker publishes that path with its normal
Open/Save/Reload completion.

The seven-row File menu requires 320 by 216 font pixels, multiplied by
integer scale. Smaller windows refuse the complete popup; existing File
keyboard commands remain available. Copy Full File Path has no shortcut in
this profile and requires enlarging the window to open the menu.

The action shares Copy's focus, current physical press serial, 1 MiB bound,
pending-writer refusal, UTF-8 MIME pair and immutable source lifecycle. It
does not create a clipboard authority shortcut in remote control. Native
compositor tests use the real File-menu pointer path and paste into a second
editor in both profiles; exact saved bytes prove the transferred value.

td-ui's safe `editor_clipboard` module captures clipboard intent
independently of any display, descriptor, clock or worker. It does not claim
system clipboard ownership; the native adapter below supplies protocol and
descriptor policy.

`Snapshot::capture` requires the active tab and expected text revision.
It captures the directed selection, editor-instance identity and at most
1 MiB of UTF-8 bytes as an immutable shared string. A nonempty selection
captures exactly that range. A collapsed selection captures the caret's
logical line, including its terminating newline if present. The final empty
line after a trailing newline, or an empty document, returns None and leaves
existing clipboard ownership untouched. An oversized range is refused
before copying bytes. Subsequent edits do not change a retained snapshot.
Debug output reports identity fields and byte counts, never the text.

`Paste::begin` captures the same active tab/revision/selection binding.
Incoming chunks are collected up to 1 MiB of raw transfer bytes, counting
CRLF before normalization. Chunks may split a UTF-8 scalar or CRLF pair.
Overflow clears the buffered prefix and permanently poisons the transfer:
further chunks and attempted admission return `limit`. Dropping a transfer
cancels it without model effects. The adapter must dispatch Event::Paste
only after successful EOF, never after timeout, cancellation or I/O error;
this pure layer cannot infer EOF or a transport failure from supplied bytes.

Controller Cut/Paste admission consumes the snapshot/transfer. It checks
editor-instance identity, active tab, exact revision and the original
directed selection before any editing. A changed text revision returns
`stale-revision`; another editor, inactive target or different selection
returns `invalid-argument`; a closed target returns `missing-tab`.
Selection is compared by value: moving away and back without editing
satisfies that value check; a native adapter must
separately cancel on focus/target transitions. Text edit followed by Undo
still has a newer revision and cannot revive an old transfer.

Cut deletes only the captured nonempty range, including the line terminator
for a line capture. The adapter retains the shared snapshot for serving
before dispatching Cut; a refusal leaves the document intact and may still
leave a useful copy. This token is not a compositor ownership
acknowledgement. Paste validates complete UTF-8 and uses ordinary
Insert admission, normalizing CRLF and rejecting unsupported controls or an
initial BOM in the resulting document. It cannot change file BOM/line-ending
mode and does not invoke Auto Fill. Empty paste is Ignored rather than
deleting the selection. Each text-changing paste or Cut is one ordinary
undo transaction, with the original selection restored on Undo. Pasting an
unselected copied line inserts its captured bytes at the caret; it does not
infer a linewise destination. Emacs C-w/M-w use the same collapsed-range
rule, including when the mark is active at the caret. Native Cut on a
read-only view refuses before changing the clipboard.
Pasting identical text follows ordinary Insert's no-op rule: collapse the
selection without changing revision, dirty state or history. That
selection-only change is not undoable; Undo still refers to the previous
text transaction. Existing document/history budgets, revision/content
counters and controller generation
admission apply before mutation. Rejected operations preserve view and input
state as well as text; accepted operations reset input and reveal the caret.
Like semantic Edit, these controller events do not require keyboard focus.
The native adapter must enforce focus and cancel pending transfers on loss.

The eventual window owns at most one copy snapshot and one incoming transfer
at a time, separately charged from document/history memory; the public
library API does not impose a process-wide allocator limit on callers.
Tests exercise byte-at-a-time Unicode/CRLF, cancellation, malformed/oversized
input, stale/foreign/inactive/selection-changed tokens, Undo, encoded-file
budgets and generation exhaustion through the production controller.
This pure layer introduces no replay command or raw consumer.

### Implemented clipboard transport prerequisite

The public `transfer` module owns the bounded paste receiver
independently of the window loop and re-exports the toolkit's writer,
`td_ui::clipboard::Outgoing`, whose contract `td-ui/DESIGN.md` records;
the paragraphs on the writer below describe that contract as the editor
relies on it. The native adapter below binds Wayland data-device objects,
received rights and selection ownership to these transport primitives.

`Incoming::begin` captures Paste intent and creates a private UnixStream
pair. It returns the producer endpoint as an owned File; the caller must
drop its local copy after handing it off so EOF can arrive. The receiver
uses std nonblocking mode, the toolkit's streaming `TextReader` over the
shared `td-widgets` read loop, a reusable 16 KiB buffer and Paste's 1 MiB
raw-byte budget. A step makes at most four read attempts, counting EINTR,
and checks the visible active tab/revision/selection before reading. This
early guard is advisory: an editor replacement with identical visible
values passes it, but final admission rejects its foreign instance. Any I/O,
budget, changed-target or clock failure permanently poisons the transfer.
Only successful EOF unlocks `finish`, which returns the Paste for final
controller admission, including editor-instance identity and UTF-8 checks.
No prefix from a failed or unfinished transfer can become an edit. Drop
cancels and closes without editing. Final admission remains mandatory even
after EOF; this helper is not authority to bypass the controller.

`Outgoing::begin` retains an immutable Arc<str> of at most 1 MiB and owns
exactly the supplied descriptor. The toolkit's private destination
owner, in its `clipboard` module over its raw module's two status
wrappers, requires a writable pipe/socket, adds O_NONBLOCK to its existing
status word and verifies readback before writing. Regular files, devices
and read-only pipes are refused, never reopened through procfs. Each step
makes at most four writes of at most 16 KiB each. Completion and explicit
Cancel restore the exact original status word with readback before std
closes the descriptor; errors are reported. Drop attempts restoration but
cannot report failure. Descriptor duplicates share status flags: callers
must supply an exclusively used write endpoint, with no other writer or
concurrent flag changes. Peer loss is an I/O failure under Rust's default
ignored SIGPIPE disposition; library embedders must retain that disposition
for ordinary std pipe writes. Post-payload restoration failure is diagnosed
as cleanup failure after sending, not a claim that no bytes arrived.
Already sent prefixes
cannot be retracted; this helper does not acknowledge remote paste success.

Both owners take caller-supplied monotonic milliseconds and have an absolute
five-second deadline from begin, never renewed by progress. Backward clock
values and clock exhaustion are refused. Completion and failure are terminal;
callers must keep stepping pending transfers, or drop them on cancellation.
These are per-transfer bounds, not a process-wide allocator or scheduling
guarantee. Metadata/flag queries are synchronous; no hard real-time guarantee
is claimed. The window adapter will separately enforce focus, MIME, serial,
object-lifetime and simultaneous-transfer admission rules.
It must also prove interoperability with real toolkit sources: this endpoint
is a socket, so a producer requiring a FIFO specifically is not supported.

The fcntl F_GETFL=3 and F_SETFL=4 commands are td-ui's surface
(`unsafe/td-ui.md`); the editor has no
additional syscall, descriptor adoption site, worker or dependency.
Confinement pins the complete raw source and constants, that the
transfer module names no raw module, and the re-export. The editor's
real socket tests cover byte-fragmented input, EOF-only admission, 1 MiB
round trips and per-step work through the receiver; the writer's own
(deadlines, cancellation, broken pipes, non-endpoint refusal and
restoration through shared descriptor aliases) are td-ui's.

### Implemented experimental native clipboard

The native `clipboard-state` control query reports device/focus flags,
supported selection class, retained source byte count and incoming/outgoing
owner presence, with the existing input-context token. It never reads
payloads, advances or cancels transfers, issues Wayland requests, changes
feedback or requests redraw. It works without focus/readiness and through
modals. These are observations, not ownership acknowledgements, transfer
receipts or action authority; no progress, target or terminal history is
reported. CONTROL.md defines the exact bounded fields and refusal rules.

The data device is the client's, bound and released under the rules
`td-ui/DESIGN.md` records; without one, clipboard commands are disabled.
When the client reports the device released with its manager's global, the
editor cancels its I/O, drops the retained text and preserves documents, as
on seat removal above.

Windows Ctrl+C/Ctrl+X/Ctrl+V, Emacs M-w/C-w/C-y and Edit menu Copy/Cut/Paste
reach the same adapter. Copy/Cut require keyboard focus and the serial from
the current actual translated key press or left-button menu press. Synthetic
requests without that serial refuse ownership changes. Repeats never acquire
ownership or start transfers. A collapsed selection offers the caret's line
unless it is the final empty line; oversized captures refuse before copying.
The client's fresh source becomes the selection at that input serial; the
editor retains the immutable snapshot behind it and then admits Cut through
the controller. Wayland provides no ownership acknowledgement; feedback says
the selection or line was offered. Undo restores a successful Cut.

The window owns at most one source snapshot, one outgoing writer and one
incoming transfer. Copy/Cut refuse while a writer is pending, bounding
retained copy bytes to 1 MiB even when ownership changes. The client reports
a cancelled source; the editor drops its snapshot while an already-started
writer may finish. A send the client hands on while a writer is pending
drops exactly its descriptor.

Offers, their budgets, the selection and its retirement are the client's
(`td-ui/DESIGN.md`): the editor pastes from the selection's preferred text
type only, reading the bytes as UTF-8. There is no PRIMARY selection,
middle-click paste or drag-and-drop editing. A selection the client retained
while unfocused cannot be pasted until focus.

Paste hands the fresh socket producer endpoint to the client's receive,
drops its local copy and collects through Incoming. It checks queued
protocol events before admitting EOF, then uses the same
revision/selection-bound controller Paste as headless tests. Focus loss,
keymap replacement, target/selection change, file/discard modal entry, the
selection's replacement or removal and Escape/Ctrl+G cancel. Cancellation is
checked after each native event, so selection-away-and-back events cannot
revive a pending paste. Empty EOF leaves the selection intact; malformed,
oversized and timed-out input never inserts a prefix. Nonempty paste is one
ordinary Insert transaction, with the documented identical-text exception;
no Auto Fill or file-format change is applied.

The event loop services pings/input while bounded transfers are pending and
caps its receive wait at 10 ms. Transfers retain their absolute five-second
clock and four-I/O-attempt step budgets. Socketpair producers are an
experimental compatibility boundary: FIFO-specific writers are unsupported.
Tests use actual SCM_RIGHTS and pipe/socket endpoints, exact native input
serials in both key profiles, menu activation, fragmented UTF-8/CRLF,
terminal cancellation, and immutable source data; offer retirement and reuse
are td-ui's tests. This does not claim live third-party toolkit clipboard
interoperability yet. The default software window remains experimental and
has no crash recovery.

### Implemented native Find

Edit exposes Find, Find Next and Find Previous. Windows Ctrl+F opens a
forward query prompt, F3 searches next and Shift+F3 searches previous.
Emacs C-s/C-r open forward/backward query prompts; Return searches, and
C-s/C-r inside that prompt explicitly submit in the chosen direction.
This is submitted literal search, not incremental isearch while typing.
Find Next/Previous without a prior query open the corresponding prompt.

The query is case-sensitive UTF-8, at most 4096 bytes, without regex or
escape interpretation. The native single-line entry accepts printable
translated scalars, Space, scalar Backspace and Ctrl+U to clear. Repeated
keys do not type or submit, and empty Return leaves the prompt open. Seed
entry with a nonempty printable selection within the limit; otherwise use
the last submitted query. Queries persist across tabs for the window's
lifetime, not on disk. Prompt plus history retain at most 8 KiB of query
bytes. The notice includes at most the final 160 scalars, an ellipsis and
caret; the six-row minibuffer can clip this text on narrow windows, especially
while the input-readiness prefix is present.
Clipboard paste into query/path entry is not implemented in this increment.

Opening cancels prefix, mark, pointer drag, repeat and pending native Paste
without changing the document selection. Entry captures editor identity,
active tab, revision and directed selection. Submission after a changed
target refuses instead of retargeting. Focus/keymap loss pauses entry with
readiness text; restoring input preserves the query. Escape/Ctrl+G cancel
entry, clear pending wrap and leave document text/selection unchanged.
File/discard dialogs keep priority and pointer document actions are blocked
while entering a query. Window close cancels entry before ordinary close.

Each submitted search dispatches the existing controller Find command.
It starts after the current selection for forward search and before it for
backward search. A missing match changes neither selection, undo history,
dirty state nor viewport: report the end/start and record that search intent.
Only the next explicit search of the same query, direction, editor instance,
active tab, revision and selection may wrap. Matching anywhere after wrap
reports that it wrapped; no match reports absence from the whole document.
That attempt consumes wrap permission even when no match exists; another
search must report the boundary again before a further wrap.
Changing query/direction, editing, switching tabs, selection motion or
cancellation invalidates pending wrap. Per-event observation prevents
selection-away-and-back from reviving it; focus/keymap loss also clears it.
Successful matches reveal the selected range through the ordinary view
controller and never create an undo entry or change text revision.

The three Find entries are followed by Replace and Go To Line. Complete panel
fitting uses the menu's current item count. Tests cover native chords
in both profiles, query entry/cancel, both directions, explicit wrap,
missing/stale/foreign targets, scalar byte limits and prompt pixels.
The headless model/replay Find interface is unchanged.

### Implemented native Replace

Windows Ctrl+H and Edit > Replace open the same modal in both window modes;
the menu supplies Emacs-profile access. Find and With are separate single-line
UTF-8 fields, each capped at 4096 bytes. Find starts from a nonempty printable
selection within that limit, otherwise the last submitted search query. With
starts empty. Tab or Shift+Tab switches fields; printable translated scalars,
Space, scalar Backspace and Ctrl+U edit only the active field. There is no
clipboard entry, multiline/escape syntax, regex or case folding. Empty Find
is refused without editing. Empty With is a deliberate deletion replacement.
Typing never searches or edits document text. Repeated keys never act.

Return finds the next match through the existing search history/controller,
selecting and revealing it without editing. Reaching the end reports it;
another explicit Return may wrap under Find's same target/query rules. Query
edits invalidate pending wrap even if the old query is later restored. Alt+R
replaces only a selection exactly equal to Find; otherwise it asks the user
to select a match with Return. It neither searches nor advances implicitly.
Alt+A replaces all nonoverlapping matches in the active document, independent
of selection. Both replacements use the existing Insert/ReplaceAll controller
commands, not typing/Auto Fill. Each successful text change is one ordinary
undo transaction. A size/history limit refuses the whole edit and retains
both fields for correction; no prefix of the replacement is applied.

Replace All with no matches reports absence without dispatching or moving
the viewport. With matches it collapses selection at document end; single
replacement collapses at its replacement end. Identical Find/With reports
unchanged text and creates no undo entry or revision, while keeping these
normal selection-collapse semantics. Undo restores each edit's original
directed selection. Replace All counts for status/no-match admission, then
the model counts for admission and constructs the replacement: three bounded
synchronous scans. This increment does not claim an event-loop latency ceiling.

The modal remains open after searches and replacements. It captures editor
identity, active tab, text revision and directed selection, refreshing that
binding only after its own successful action. Other target changes refuse
submission instead of silently operating on the changed target. Opening
cancels input prefix/mark, drag, repeat, pending Paste and pending wrap while
preserving selection. Document pointer actions are blocked. File/discard
dialogs keep priority; focus/keymap loss pauses entry visibly without losing
fields. Escape/C-g closes and cancels pending wrap; completed replacements
stay edited and can be undone after closing. Window close dismisses entry
before normal dirty-document questions. Neither cancellation path rolls back
already confirmed edits.

The minibuffer shows result, Find/With tails (24 scalars each with ellipses),
active-field marker and action guidance. While paused, readiness replaces the
result line without discarding it, keeping close/clear guidance in six rows
at 320 pixels wide. Narrower windows retain the ordinary clipping rule. Field
switches retain the result; a changed field or a new action supersedes it.
Both fields plus retained search
history hold at most 12 KiB of text, with no document-sized modal snapshot.
Replace precedes Go To Line, making Edit thirteen rows: its complete popup
requires 320 by 360 pixels at scale 1 (previously 336 high), multiplied by
the integer scale. Windows Ctrl+H remains available below that height;
the Emacs profile requires enlarging the window for menu access.

### Implemented named command prompt

Emacs M-x and Help > Command open a bounded modal command-name prompt.
The Help entry works in either key profile; no Windows key binding is added.
The prompt keeps its entry inline in td-alloc’s fixed text storage.
It starts empty and accepts at most 64 lowercase ASCII letters or
hyphens, ignoring other chords rather than inserting text into the document.
Backspace removes a character and Ctrl+U clears entry. Tab completes the
longest common prefix of the registered names; a unique match completes its
whole name. No match preserves input and shows an error. Empty or ambiguous
completion never chooses a command. Return requires an exact registered name;
an unknown or incomplete name remains editable with feedback. Repeated keys
never enter, complete, cancel or run commands. No command runs while typing.

The prompt shows the match count and at most the first three names in lexical
order as hints. Type a prefix to narrow them. Like the other bitmap modals,
it clips to six notice rows on narrow windows; resizing does not lose input.
Help needs 320 by 120 scaled pixels for its three complete rows (About,
Command and Keys). M-x remains available without a fitting menu.

The closed registry is exactly:

| Name | Existing action |
| --- | --- |
| `auto-fill-mode` | Toggle the active tab's Auto Fill. |
| `display-line-numbers-mode` | Toggle the whole window's line-number gutter. |
| `fill-paragraph` | Fill its current paragraph. |
| `goto-line` | Open Go To Line. |
| `ispell-buffer` | Check the whole active document on demand. |
| `next-misspelling` | Select the next stored range, without wrapping. |
| `previous-misspelling` | Select the previous stored range, without wrapping. |
| `set-fill-column` | Open Fill Column. |

These names dispatch the same native item handler as menu activation. Toggle
commands use the setting at execution; this prompt does not display or imply
a captured setting. Numeric commands open their own captured-setting/target
prompt without editing text. There is no evaluation, argument syntax, shell,
subprocess, executable lookup, dynamic registration, plugin or interpreter.

Command entry pins editor identity, active tab, text revision and directed
selection. Return refuses a changed target rather than applying to another
document. Opening clears key prefix/mark, pointer drag/repeat state, pending
Paste and search wrapping; it preserves text and selection. Document pointer
input is blocked while modal. Escape/C-g cancels entry (and any active spelling
scan under its window-wide cancellation rule). Focus/keymap loss pauses entry
with visible guidance and preserves the name. Window close dismisses entry
before the ordinary close flow. File/discard dialogs keep priority.

### Implemented numeric prompts: Go To Line and Fill Column

Go To Line and Fill Column share the `number` prompt implementation,
with separate range checks and commands. No old numeric-entry path remains.

Format > Fill Column opens the same numeric modal in either profile. It
shows the setting captured at opening and starts with empty input. The
entry uses the same fixed storage as the command prompt. At most 20
ASCII decimal digits are accepted, including leading zeros; Return accepts
only a representable value from 20 through 240. Empty/out-of-range/overflow
input remains visible with an error for correction, including `2400` rather
than silently truncating it to `240`. Backspace, Ctrl+U, Escape/C-g, repeat
suppression, focus pause and pointer blocking match Go To Line. There is no
new direct key binding. Fill Column follows Fill Paragraph, before the
spelling commands. The larger Edit menu follows its current item-count
minimum under the native menu contract.
Format requires 320 by 264 pixels at scale 1 with Line Numbers appended;
multiply both axes by the integer scale. At smaller heights its entire popup
is refused with the existing enlargement notice. F6 and F7 remain available
without their menus. Named commands also remain available without a
fitting menu, including Fill Column and Line Numbers.

The fill-column prompt additionally captures the original fill setting,
since setting changes do not advance text revision. A changed setting at
submission refuses along with a changed editor/tab/revision/selection.
Applying dispatches the existing `FillColumn` controller command: it does
not change text, selection, saved state or undo history, and affects no other
tab. It does not reflow immediately or enable Auto Fill. The next explicit
Fill Paragraph or Auto Fill typing uses the new setting. The setting is
per-document in-memory state, not persisted to files or a config directory.

Edit > Go To Line or native F6 opens a numeric prompt in either key profile.
F6 remains available when the complete Edit menu cannot fit; Ctrl+G retains
its existing Cancel meaning, including inside this prompt. F10 and menu
navigation also provide keyboard access. Entry
starts empty and accepts at most 20 ASCII decimal digits, scalar Backspace
and Ctrl+U to clear. Repeated keys do not type or submit. Return requires a
positive, representable number naming an existing logical line. Empty, zero,
overflow and out-of-range input retain the prompt and show an error so the
user can correct it. Leading zeros are accepted; signs, whitespace and other
characters are ignored. Escape/Ctrl+G cancel without moving selection.
Error text precedes the ordinary prompt/help so it remains visible at the
320-pixel menu minimum width even with a paused-input prefix. As with other
prompts, extremely narrow windows may clip the six-row notice.
The platform-independent 20-digit entry bound accommodates 64-bit numbers;
values overflowing `usize`, including on 32-bit hosts, refuse normally.

Logical lines are one-based and delimited only by normalized LF bytes,
independent of soft wrapping or viewport width. Every document has line 1;
a final LF creates a final empty line. A valid destination collapses selection
at the first byte of that line and reveals the caret through the ordinary
controller. Invalid destinations do not clamp or change selection, viewport,
generation, text, revision, saved state or undo history. The model's
`GoToLine` command scans at most the bounded document once without building
a line index or copying text. Replay exposes `go-to-line TAB REVISION LINE`
through the same controller command; the arguments are tab-separated on wire.

The prompt captures editor identity, active tab, revision and directed
selection. Submission refuses a changed target instead of moving another
document. Opening cancels prefix/mark, drag, repeat, pending search wrap and
native Paste while preserving selection. Document pointer actions are blocked
and file/discard dialogs retain priority. Focus/keymap loss pauses entry
visibly without losing digits. Window close cancels it before normal close
handling. The largest fixed menu has thirteen rows (a 320 by 360 pixel
minimum at scale 1) and is shown only when
its complete panel fits, using the existing scale bounds. Native tests cover
both profiles, real digit/Return events, invalid input, focus pause, stale
targets, close cancellation and prompt restoration. The shared command is
also tested through replay, including UTF-8 offsets and empty final lines.

### Version-1 compatibility target

Use core `wl_compositor`, `wl_shm`, `wl_seat`, and `xdg_wm_base`; clipboard
uses core `wl_data_device_manager` version 3 when available. Bind
`wl_compositor` at version 4, `wl_shm` at 1, `xdg_wm_base` at 1, and
`wl_seat` at the highest available version from 5 through 7. Lower required
versions are refused; higher advertised versions are capped. Allocate
object IDs densely. Missing optional globals disable their feature.
Missing required globals produce a named
error. Bound all wire messages and received descriptor queues; clean up
descriptors on parse errors and disconnects. Answer shell pings while I/O or
spelling is in progress. Configure dimensions follow the rendering rules above.

Resolve normal Wayland environment conventions, including an absolute or
relative `WAYLAND_DISPLAY`, `XDG_RUNTIME_DIR`, and inherited `WAYLAND_SOCKET`.
Descriptor adoption for the latter must be included in the audited boundary.
No compositor-private global, readiness socket, `/dev/input`, `/dev/fb0`, td
account database, fixed UID, or td-specific environment variable is required.

Version 1 supports the US English keyboard layout, including Shift, Caps
Lock, Control and Alt, under td-compositor and an independent compositor
configured with its ordinary US keymap. It accepts the supplied self-contained
XKB text-v1 map by meaning, not equality to `keyboard::XKB_KEYMAP` bytes.
The bounded parser reads keycodes, modifier assignments, key symbols and
table-driven XKB types: their modifier mask, level maps and preserve masks.
It resolves virtual modifiers, including NumLock, to real masks from the
supplied map; it does not whitelist type names or assume fixed modifier bit
positions. This covers the ordinary US map's alphabetic, keypad and function
key types, including Ctrl+Alt function-key levels. Unhandled keysyms at those
levels are ignored rather than interpreted as text or system commands.
The compositor's modifiers event is authoritative for depressed, latched
and locked state; the client never executes XKB actions such as VT switching.

Additional declarations for unused keys/types are parsed and ignored.
Unsupported symbol-selection semantics on a used key, redirect actions,
or additional layout groups refuse keyboard activation with the exact item
named. Includes are refused: no keymap file is loaded from the host. The
whole map is validated before accepting text input. A later unsupported map
cancels repeat and disables keyboard input while retaining documents and
pointer/menu access. Limit the text-v1 payload to 1 MiB including an optional
single trailing NUL, with no interior NUL. Limit the parser to 200,000 tokens,
nesting depth 32, 768 keycode names including aliases, 256 types, 24 virtual
modifiers, 16 levels per key/type, 1024 compatibility interpretations and
1536 modifier-map targets; overflows refuse the map. Sparse keycode values
do not allocate a dense table.

The initial translated set is ASCII printable text, Tab/Enter, navigation
and editing keys, F1-F12 and the profile's shortcut keys. Caps affects letters;
Num Lock selects digits versus navigation on the keypad. Non-US layouts,
AltGr levels, dead keys and compose/IME input are outside version 1 and are
diagnosed, never substituted with US physical-key translation. UTF-8 outside
ASCII remains editable through files, clipboard and semantic Insert commands.
The required independent-compositor fixture is Weston with its default US
map; a serialized fixture and live input/pixel test must both pass before
claiming host compatibility. Weston is a test environment, not a runtime or
target build dependency.

### Implemented keyboard compiler

`xkb::TypeCatalog` validates the bounded lexical envelope and compiles type
tables, not whole keyboard semantics. It requires one self-contained
`xkb_keymap` with unique keycodes, types, compatibility and symbols sections;
optional geometry is lexically bounded and otherwise ignored. There is no
file lookup or action execution. Comments and quoted names do not affect
delimiter depth; supported string escapes are backslash, quote, `n`, `r`,
and `t`. Other escapes, includes and malformed delimiters are diagnosed.

Type names are arbitrary. A type's `modifiers`, `map`, `preserve` and
`level_name` declarations compile to a lookup table. Missing matches select
level zero; preserve-only entries imply level zero. Selection reports
XKB-mode consumed masks (type mask minus the selected preserve mask), not
GTK-mode consumption. Virtual declarations and explicit real encodings are
collected across types, compatibility and symbols. `keyboard::Keymap` supplies
the remaining bindings derived from the map; neither API guesses Alt or
NumLock. Explicit encodings are ORed with implicit modifier-map bindings.
Entries requiring unbound virtuals are inactive, not zero-mask
matches. Numeric type masks are restricted to the eight predefined real
bits; virtuals must be named, with explicit encodings allowed across all
32 state bits. Distinct modifier expressions can resolve to the same mask
(for example Alt and Meta sharing Mod1); the first declared active entry
wins, including preserve-only entries, as in XKB. Duplicate definitions of
the same expression and entries outside the declared modifier mask are
refused. Keywords and named level prefixes are case-insensitive; quoted
type names and virtual modifier names retain their case. Unsupported assignment
fields on unused types are retained as named diagnostics and refuse only
when that type is resolved. This parses compiled tables, not source-level
type defaults, includes or merge operations.

`keyboard::Keymap::parse` compiles keycodes, aliases, symbols, real modifier
maps and compatibility interpretations from the same token stream. Keycodes
are XKB numbers, at least eight; lookup and translation take Wayland/evdev
numbers and add eight with checked arithmetic. Duplicate names/codes, alias
cycles or missing targets, duplicate symbol definitions, conflicting real
modifier assignments and out-of-range declared keycodes are refused. An
indirect modifier-map keysym selects the lowest retained level, then lowest
keycode, after type normalization.
Explicit key types have arbitrary names. Absent types use XKB's standard
one/two/four-level inference rules for ASCII case and keypad symbols; the
selected declaration supplies the semantics, not a hardcoded type table.
Symbols are truncated or padded with NoSymbol to that type's level count.

Interpretations match specific keysyms before wildcard symbols, then
Exactly, AllOf, NoneOf, AnyOf and AnyOfOrNone predicates, preserving source
order for equal priority. Identical headers are refused rather than applying
source merge operations. Ordered interpretation/key defaults, explicit key
repeat and explicit key virtual-modifier assignments are supported. At higher
levels, `useModMapMods=level1` predicates test an empty modmap; matching
actions still use the key's real map for their `modMapMods` operand. Those
higher-level matches do not add virtual bindings. Other implicit virtual
bindings OR the matched keys' real modifier maps. NoSymbol does not match
interpretations. Repeat comes from the first
level's winning interpretation, or defaults to true for a nonempty first
symbol and false for NoSymbol; an explicit key repeat value wins.

SetMods, LatchMods and LockMods operands identify the logical Shift, Caps,
Control, Alt/Meta and NumLock masks. Without a modifier action, the key's
real assignment supplies its role. Actions are never executed. Ambiguous
overlapping role masks, high-bit role encodings, explicit actions on used
keys and unsupported modifier-key actions are refused. Compatibility actions
for non-modifier keys, such as server VT switching, cannot become editor
commands. RedirectKey is refused anywhere. A used key means one with a real
modifier assignment or a supported text/command/modifier symbol after type
normalization. Every handled real-mask combination is validated on used keys.
Unsupported properties on unused keys/types do not activate them. Only one
symbol per level and one layout group are admitted; malformed declarations,
source merge operations and unsupported section-level syntax are refused.

`lookup` reports selected symbol identity, level, consumed mask and repeat
eligibility; unknown numeric vocabulary remains named. `translate` returns a
logical chord or an ignored-key result. The supplied depressed, latched and
locked masks are unioned without mutating state; nonzero groups and bits
outside the derived profile are diagnosed. These event-local refusals have
typed `InputError::UnsupportedState` and `UnsupportedSymbol` outcomes,
distinct from compilation diagnostics; adapters report and ignore that event
without disabling the validated map. Unknown/overflowing key numbers are
ignored before state admission. The key iterator also uses evdev numbers.
Unconsumed XKB real Lock (mask 2) uppercases ASCII letters after type
selection, regardless of which key/action sets it. A remapped Caps role is
admitted for type selection but does not invent a new capitalization rule.
Consumed Control/Alt do not become shortcuts;
preserved modifiers do. Alphabetic shortcuts normalize case and retain real
Shift intent (`C-S-s`), without treating Caps Lock as Shift. ISO_Left_Tab
produces `S-Tab`; keypad digits/operators become ASCII and keypad navigation
becomes its ordinary command. F13-F35, system/media keysyms and unsupported
function-key system-action levels are ignored. Other out-of-profile symbols
are diagnosed on use, never substituted with physical US text.

`TypeCatalog::parse` alone remains insufficient for keyboard activation.
td-ui's client calls the full td-keyboard compiler at its keymap consumer
(`unsafe/td-ui.md`). Confinement tests pin the raw boundary and the
compiler/seat access roster. The client owns the keyboard state and
uses `td_ui::keyboard` and `td_ui::repeat`. The editor reaches them
only through the client's typed outcomes and
accessors, and no editor file names the compiler or the repeat policy.
The client's `Input` owns repeat scheduling separately; the compiler's
repeat metadata alone is not a timer or held-key state.

`td-ui/tests/fixtures/us.xkb` is a complete libxkbcommon-compiled
evdev/pc105/US map with upstream license/provenance, not a captured Weston
keymap. All 26 type tables are checked against independently generated
libxkbcommon level and
consumed-mask results for every real-mask combination. Another independent
oracle checks 106 US keys' levels, keysyms, consumed masks and repeat flags
across all 32 supported real-mask states. The td map is also
read from its existing source for tests; no production compositor keyboard
module is imported. These fixtures do not replace the live Weston test.

## Embedding the document view

td-news shows an article in a read-only document pane, td-mail shows
a message in one and composes a draft in an editable one, in their
own windows beside the toolkit's lists, instead of calling out to
an editor process; td-review shows a branch's preview in a read-only
one, its diff lines inked, so a reviewer selects and copies it. The
pane is td-ui's editor core (`td_ui::editor` and its `editor_*`
siblings, `td-ui/DESIGN.md`, "Editor core"), the document model,
controller, keys, layout, scene and clipboard capture
this editor's own window drives, so each host depends on `td-ui` alone
and its recipe stages no editor tree
(`applications/updates.md#td-mail-and-td-news`, "The pane is td-ui's"
and "Composing in place"). The host owns the window, the surface, the
event loop and every widget around the pane; the pane is a
`td_ui::editor::Controller` from `Controller::pane`, placed by
`Event::Frame` with the pane's rectangle and the host's surface on each
configure, and repainted through `Controller::scene` into a raster over
the host's surface with `Geometry::bounds` as the clip. The host
translates its keyboard and pointer input into the controller's existing
`Event::Key` chords and `Event::Pointer` physical pixels; ticks, focus
and scroll are the same events the editor's own adapter sends. Requests
the controller returns (files, clipboard, prompts) are the host's to
serve or ignore: a reader ignores them all; td-mail's composer serves
`save` by writing the document's `save_snapshot` bytes over the retained
draft, whole or not at all, and answering `Event::Saved`, `close-tab` by
popping a clean draft or asking about a dirty one (the window's own
close request puts the same question), and `cut`, `copy` and `paste`
with a kill ring of its own, an `editor_clipboard::Snapshot` captured
into memory and returned through `editor_clipboard::Paste`, so the
document's bounds hold and the editor's own `Event::Cut`/`Event::Paste`
apply; the toolkit's data path, for the system clipboard, is a later
increment. A pane the host loads without `ReadOnly` is editable, and the
host sets `Command::AutoFill(true)` on a mail draft as the editor's own
window does. A host whose text is its own, td-pass's vault entries,
clears `Event::Fillable` instead, copies and cuts through
`Snapshot::capture_selection` rather than the whole-line capture, finds
through `editor_search::History`, and sends `Event::Clear` on lock
(`td-ui/DESIGN.md`, "Editor core").

What the pane does not do: it draws no menu bar, tab strip, minibuffer or
status row (so notices are the host's to show), owns no Wayland surface,
control socket, file I/O, spelling scan or `$EDITOR` process contract,
adds nothing to the replay wire, and is not reached by the control socket's
state frames, whose `window` extent and tab kinds describe the editor's
own window. The hosts' own designs (`td-news`, `td-mail`) specify their
windows, lists and the compose flow; the `$EDITOR` process contract below
remains the editor's own, for callers outside this tree and for td-jail.

## `$EDITOR`, td-mail, and td-jail

The implemented command contract is `td-editor [options] -- [file ...]`.
The separator is optional except before dash-prefixed paths. With no files,
the editor opens an Untitled tab. `--window` remains an explicit alias for
the same file-window path, not a second implementation. `--replay`,
`--preview`, `--window-preview`, `--font-license` and `--help` retain their
explicit nondefault meanings; unknown options fail before opening a window.
The editor opens the requested paths in tabs and stays in the foreground
until the invocation's
window closes. No implicit daemon, single-instance forwarding, shell
interpretation of filenames, terminal input requirement, or background fork.
This lets a caller set `EDITOR` to an executable path and wait normally.
Exit 0 means the user completed the session (including an explicit discard),
not that every file was saved. Invocation, open, and fatal runtime failures
have nonzero status and diagnostics on stderr.

A native process case invokes that ordinary argument path with multiple
relative filenames, including a dash prefix, spaces, Unicode and shell
metacharacters after `--`. It edits and saves an existing file and creates
a missing one only on Save. The invoked child remains alive through mapped
frames and completed saves, then exits successfully on explicit Quit. A
shared-offset inherited stdin file remains unread and stdout stays empty.
This is foreground local-call evidence, not terminal control, td-mail draft
retention, td-jail confinement or GPU rendering proof. Experimental local
use still has no crash recovery; retain backups for important work.

The editor inherits the caller's filesystem namespace, working directory,
and Wayland connection environment. It never escapes a jail to find a host
editor or file. `sockets=wayland` grants the display connection only: it does
not install the executable, provide its runtime closure, grant file access,
share a control socket, or enable GPU devices.

td-editor is a general text editor. Version 1 neither submits mail nor
interprets MML, starts a mail transport, or manages attachment lifetimes.
Those are outside this editor increment. td-mail retains local drafts and
their sidecars; Save As does not move or rewrite attachment references.

The caller this contract was designed for was td-mail (then the
standalone `tmc` repository, now `td-mail/` in this tree), which ran
`[ui].editor`, then `$EDITOR`, then `vi` on the retained draft: a
plain-word command directly, anything else through `sh -c` with the
pathname as a quoted positional argument, a background thread reaping
the child. td-mail no longer launches an editor: it composes in the
embedded document view (see "Embedding the document view"), and its
`editor` key is accepted and ignored. The contract stands for callers
outside this tree. Local retention and submission are td-mail's.

`src/compose.rs` creates mode-0600 `.eml` files inside a mode-0700 directory,
using `$XDG_STATE_HOME/td-mail/drafts`, then `$HOME/.local/state/td-mail/drafts`.
Only absolute roots are accepted; runtime storage is no longer selected.
The draft format includes mail headers, `--text follows this line--`, and
potential MML attachment tags pointing to retained sidecar files. Preserve
these bytes as ordinary text. Saving the draft elsewhere does not copy
its referenced attachments. Recognizing or submitting mail is a separate
product capability. The caller retains sidecars until explicit user removal.
td-mail/README.md owns the local
retention, private-directory and MML-representability details.

A caller passes the file's original OS bytes as one argument.
Integration must preserve that identity; td-editor cannot recover bytes
already changed by its parent. Do not add shell evaluation to the
editor. The editor leaves the caller's inherited terminal input
untouched.

The `mail` package (`recipes/src/recipes/mail.rs`) used to copy the
static `td-editor` recipe output and its debug companion beside td-mail
as `/app/bin/td-editor` and set `EDITOR=/app/bin/td-editor` in its
manifest, for the child td-mail launched; it ships no editor now, and
its manifest carries no environment. The static executable, its font and
licence notices compiled in, remains the `td-editor` recipe's output,
checked by td-editor-test, linked at `/bin/td-editor` in the system
image, and available to a package that needs a `$EDITOR` the same way.
The in-jail acceptance test this section used to owe, td-mail launching
the editor inside its jail, is moot: the draft is
edited in td-mail's own window, and td-mail's session test proves the
retained file, its edit, save and discard, and the window's close asking
about an unsaved draft.

## Test and control architecture

Default `tests/control_process.rs` launches the real editor executable with
literal CLI file/dictionary/control arguments and an isolated test Wayland
peer. Requests cross the private Unix endpoint into the production event
loop and file/spelling workers; the test never accesses a Window/controller.
It verifies edits/undo/redo, saved BOM/CRLF bytes, callback fences, close
dialog replay refusal, pointer-menu and pinned non-file prompt actions
without keyboard focus, clean exit/endpoint cleanup and fatal display loss
without an implicit save after a configured frame (exit 1 plus the display
disconnect diagnostic, not an arbitrary crash). Helpers bound
accept/read/write/job/exit waits; each control exchange has a ten-second
absolute I/O deadline and each connected peer a thirty-second lifetime;
owned child/peer guards clean up on assertion failure. The display fixture
supports one main surface with 640x480 packed XRGB buffers, checking their
wire dimensions independently of control replies. It rejects second surfaces
and unlisted requests explicitly; a new legitimate production request needs
an accompanying fixture update. It emits callbacks/releases but
deliberately discards SHM descriptors. Existing transport/pixel tests own
the mapped-buffer oracle. This process proof neither substitutes for a real
compositor nor proves GPU, jail or caller `$EDITOR` integration.

The native `tests/support/native_compositor.rs` fixture runs both key
profiles in disposable td-compositor processes. Its manifest declares
`native-compositor-tests = true`: ready's host preflight and gate 325 build
the explicit compositor tool and run the ignored native cases. Bare Cargo
tests still require an absolute `TD_TEST_COMPOSITOR` path and explicit
ignored-test selection. The fixture drives the compositor through the shared
`td-test-compositor` harness, whose ordinary suite runs the bounded
observation/capture decoders. TESTING.md defines tool preparation,
narrowing, non-vacuous result checks, ownership and cancellation boundaries.
The owned compositor starts with an empty inherited environment, an owner
stdin lifetime and separate input/capture grants. Session readiness, numbered
input receipts, applied client-publication snapshots and completed PPM output
follow [AUTOMATION.md](../td-compositor/AUTOMATION.md). No host display,
configuration, external compositor or device is used.

A native control-worker scenario shares the exact edit/spelling/save and
dirty-close command sequence with the strict protocol-peer test. With
td-compositor's real keymap initialized, it verifies stale spelling/edit
refusal, Replace All with Undo/Redo, exact spelling pages, BOM/CRLF save
bytes, a second dirty Unicode tab, cancelled close and replay-refused old
dialog IDs before explicit discard. It ends with exactly one active saved
tab at revision 4, complete text/selection/format state, and a correlated
`warm` pixel prefix. It uses editor control mutations deliberately, not
synthetic compositor keys, and needs no clipboard scheduling grant. The
no-keyboard-focus protocol-peer variant remains a separate default test.
Intermediate tab and dialog rendering is outside this scenario's visual
oracle; only the final document frame and pixels are asserted.

A second shared prompt scenario opens Find, Replace and Help > Command
through native compositor clicks, then submits remote prompt answers with
the current input generation. It verifies Find-seeded replacement, command
completion to the fill-column prompt, and a stored column of 80 through
exact paragraph wrapping and saved bytes. Final full tab state, retired
prompt and correlated `word` pixels are required. Its default protocol-peer
variant still requires every pointer and prompt answer to work without
keyboard focus; the native variant explicitly requires keyboard readiness.
Native keyboard entry into prompts is not exercised by this case. Menu,
prompt and the wrapped second row's pixels are not asserted; transitions
and complete wrapping use semantic state and disk bytes before the
independent first-row document-pixel check.

A native display-loss case first proves exact dirty text/tab state and a
correlated `xoriginal` pixel prefix while the associated file stays clean.
Closing only the owned compositor's lifetime pipe must reap it normally,
then the editor must exit with status 1, report Wayland loss, remove its
control endpoint and preserve the original disk bytes. No editor Quit,
Save or discard answer is sent. This covers normal headless owner-EOF
shutdown with a live dirty client, not a kernel kill or hardware failure.

A native conflict-recovery case externally changes an associated file
while the editor holds different dirty text. Save must report its exact
failed job and conflict question. Cancel and repeat Save must mint a fresh
dialog; the old Reload answer and a premature Discard Reload both refuse.
The current Reload answer only opens the second discard question and
preserves exact dirty state/text and external disk bytes. Cancel there must
also retire the dialog and preserve both versions. A third Save conflict
must reject the cancelled discard answer before its own Reload question.
Explicit Discard Reload must complete its revision-pinned job, retire the
dialog, preserve tab identity, adopt exact clean replacement state/text,
and show correlated
`outside` pixels without overwriting the external file. This is completed
ordinary conflict recovery, not cancellation during an in-flight read or
an assertion about intermediate dialog pixels.

A native Open/Save As case uses literal filenames containing spaces,
leading dashes and non-UTF-8 bytes. Opening the missing path must create a
dirty empty second tab without creating a file. Save As publishes its
edited bytes only at a different literal path. After another edit and
switch to tab 1, duplicate Open must select the same dirty tab 2 at its
current revision without replacing text or disk. Capture is explicitly
fenced to tab 2/revision 2 with correlated `xnew` pixels. Plain Save then
writes the new association, preserves tab 1's state/file, and leaves the
original missing path absent. The existing tab-1 capture helper delegates
to the same explicit-target frame/pixel oracle.
Tab-title pixels are not asserted. Process survival and completed frames
exclude a title-rendering crash, but do not prove the escaped title's
appearance.

The editor maps normally, then compositor fullscreen leaves an 800x576
scale-one client beneath the 24-pixel desktop bar. Shift+A, released-Shift b
and Windows Ctrl+Z / Emacs Ctrl+/ use real evdev-code routing, keymap and
modifier messages, never decoded editor key/Insert/Undo control requests.
Remote queries assert exact text revisions and bytes, then native callback
snapshots must name the expected tab/revision and dimensions. Capture is
bracketed by a stable positive client publication newer than the pre-input
snapshot, with matching session/window/client and completed-output bounds.
The document prefix at output (8,72) must match Aone, Abone, then Aone
painted with the pinned Unifont and existing editor raster (the harness
starts the editor with `TD_UI_FACE=bitmap`), excluding only
the one-pixel blinking caret column when it falls within that prefix.
This is a shared-font/raster oracle
for actual transported pixels, not an independent test of the font painter.
Caret-only redraws can advance publication, so semantic state and pixel
checks remain necessary. Save verifies exact disk bytes; normal shutdown
checks editor control cleanup and owner-EOF compositor directory removal.
Guards reap the editor before its compositor before deleting fixture files.

The native pointer case uses complete output-coordinate reports to drag
over exactly `one`, release, then move unheld before replacing the selection
with `b`. Exact state and captured `b two` pixels prove the selected extent
and release behavior. Undo restores the document; a click collapses its
restored selection. Native clicks open Edit > Find and native Escape closes
it; callbacks, restored document pixels and saved bytes are checked too.
This also exercises the real cursor role/first-buffer ordering on enter.
The case checks menu/prompt transitions semantically and document pixels
after dismissal; it does not assert open menu/prompt pixels or caret
visibility. Those are separate visual-coverage boundaries.

The native vertical-wheel case opens 64 numbered lines, keeps the pointer
inside the document but outside the captured prefix, and routes complete
reports with vertical detents -1, -1, then +2. Exact viewport rows 3, 6,
then 0 pin the evdev sign conversion, three-rows-per-detent adapter policy
and accumulation. Each step checks unchanged document revision, full text,
selection and caret, a fresh callback/client-publication bracket and the
captured first visible row. Large detents also clamp to first row 34 of the
last page (65 rows including the final empty line, 31 visible) and back to
zero. Repeated outward reports at each bound owe no redraw; the following
inward reports must reach rows 31 and 3. Disk bytes remain unchanged.

A horizontal-wheel case uses a 130-cell ASCII line. A horizontal report
with Soft Wrap enabled keeps column zero; a subsequent native menu-open
event fences that assertion before Format > Soft Wrap disables wrapping.
Two-axis reports then clamp vertical motion at row zero and move horizontally
through columns 3, 33, 30, 0 and 3. Column 33 is the last page, including
the trailing caret cell. Repeated outward reports at the bounds are followed
by inward reports, with no frame requirement for a clamped no-op itself.
Exact state, unmodified text/revision/caret/selection/disk and captured
alphabetic prefixes are checked. High-resolution scrolling is not covered.

This proves native keyboard/pointer/menu/wheel/state/callback/pixel
integration, not GPU, hardware input, jail or caller `$EDITOR` integration.
The native inter-client clipboard case starts two editor processes in one
owned compositor. Routed Ctrl+A/Ctrl+X cuts UTF-8 containing an accented
scalar, a combining sequence, a non-BMP scalar and line breaks. Editing the
source to `b` must not replace the published snapshot. After the destination
receives keyboard focus, it stays empty until routed Ctrl+V; Paste must
insert the complete pre-cut bytes in one revision. Distinct window/client
identities, source focus loss, unchanged source text, exact saved bytes and
normal two-editor/compositor teardown are asserted. The source then exits;
after its window disappears, native Select All/Paste in the still-focused
destination must produce fresh no-offer feedback and preserve the complete
selection, revision, text and saved bytes. Native Right collapses the
selection without editing. Source `b` and the destination's ASCII `clip`
prefix have callback/publication/capture fences, including after that
collapse. The feedback assertion pins current diagnostic wording, not a
stable error-code API. Unicode glyph pixels
are not covered by this process case. No editor clipboard or decoded-key
control request supplies the data. This exercises ordinary Wayland
selection authority, not physical trusted-input authorization.

An Emacs-profile variant runs the same two-editor case. Routed C-Home,
C-Space and C-End select the complete directed byte range through the
active mark before C-w cuts it; C-y pastes the immutable UTF-8 snapshot
into the second Emacs editor. Repeat the marked selection and C-y after
owner exit to check the same fresh no-offer refusal. C-g then deactivates
and collapses the mark at its caret, dismisses feedback and preserves
revision/text/disk bytes. That collapse receives the same publication and
pixel fence as Right in the Windows case, which retains non-modal
feedback after motion. These are profile-specific
input paths to the same ordinary Wayland clipboard, not a kill ring.
Two additional native cases exercise Copy without any following Cut:
Windows Ctrl+C and Emacs M-w (routed Left Alt plus W). Fresh
selection-offered feedback fences the command before asserting unchanged
directed selection, revision, text and disk. Replacing the source with `b`
then takes one revision rather than Cut's two. Paste into the second
editor must still receive the complete pre-replacement UTF-8 snapshot.
Both cases retain the source/destination capture fences and owner-exit
refusal, profile-specific collapse and saved-byte checks above. Offered
feedback means local publication, not compositor acknowledgement; the
actual inter-client transfer independently proves the usable selection.
The core and mail pane tests cover collapsed-selection line Copy and Cut,
including the line terminator, preserved caret on Copy, and one-step Undo
after Cut.
All four cases opt into the compositor's separate clipboard-transfer hold
grant. Before successful Paste, arm hold 1 for the focused destination and
route Paste, then require compositor `held` and editor `incoming=1` with
unchanged empty document/selection/revision. Native Escape (Windows) or C-g
(Emacs) must clear both incoming state and pasting feedback within four
seconds measured before Paste dispatch, below its five-second read deadline.
This excludes timeout followed by late Cancel clearing the timeout notice.
A publication/callback check follows cancellation. Release the
held endpoint only after cancellation; fresh source send-failure feedback
proves the source processed the now-closed receiver rather than merely
seeing compositor queue admission. This failure must also be observed within
four seconds measured before release, below its five-second write deadline.
Both full tab states and disk bytes remain
unchanged, and the following fresh Paste must succeed with the original UTF-8
snapshot. No pause is inferred from payload size or timing, and no editor
control mutation performs the clipboard action. The hold grant is absent
from unrelated native keyboard/pointer/wheel sessions.
Before the final successful Paste, a second held receive loses focus via
the compositor's ordinary named-window control command. Real Wayland leave
and selection retirement must settle to destination focus=0, selection=none,
incoming=0, retired pasting feedback and unchanged full tab/text/disk state
within four seconds measured before Paste, below its five-second read
deadline. Result feedback may persist; it need not be blank. The source
gains focus without changing its full tab state. The compositor reports the
second hold invalidated and refuses release. Returning focus restores a
UTF-8 offer and correlated blank destination pixels but does not revive
that hold; the final
fresh Paste still succeeds. Invalidation closes the held descriptor before
source delivery, so empty EOF can race keyboard leave. This scenario proves
settled focus/offer/transfer state and the compositor's stale-release fence,
not which editor cancellation path wins that race.
The source-exit phase also starts with a third held Paste after saving the
destination's successful original snapshot. Observe held/incoming=1 before
normal source shutdown. Its window must disappear, the still-focused
destination must retire the selection and pending input, and the compositor
must invalidate hold 3 and refuse release. Exact saved revision, collapsed
selection/caret, text and both disk files remain unchanged. All these
observations finish within four seconds measured before Paste to exclude
the independent five-second read deadline. The existing fresh no-offer
Paste refusal then runs with the entire destination selected. EOF can
race selection retirement here; this proves settled owner-exit behavior,
not a particular editor diagnostic ordering or clipboard-manager
persistence.
The four-second evidence budgets fail closed on a starved host. They must
not restart after observing held state, which would allow an earlier reader
deadline to masquerade as the tested cancellation or lifecycle transition.
Weston remains separate optional interoperability evidence below.

The opt-in `disposable_weston_runs_the_production_editor_and_control_workers`
test runs the `weston` on `PATH` with the upstream `test-plugin.so` beside
it: under the same resolved prefix (`lib`, `lib64` or the multiarch `lib`
directory), or in the `tests/` of the meson build tree that binary was
built in, since upstream does not install the plugin; it fails naming
where it looked when there is none. It starts an owned headless
Pixman/kiosk compositor
with a private runtime/socket, an empty inherited environment and no user
configuration. The upstream plugin supplies the test seat; stock Weston 10.0.2
headless has no seat and the file-window required-seat policy remains intact.
The test checks 1024x768 frame callbacks, real keyboard-map/focus readiness,
decoded remote Find and prompt cancellation, editing/undo/redo, spelling/save
workers, exact BOM/CRLF bytes, foreground lifetime and clean control shutdown.
Child guards reap the editor before Weston before removing the fixture.
The native constructor-order regression and the synthetic peer's fresh-ID
frontier run without Weston in the ordinary gate. Weston and its test plugin
are host test tooling only, never Cargo dependencies or shipped artifacts.
This proves real-compositor protocol/callback interoperability, not physical
input injection, scanout/pixel correctness, GPU rendering, or td-mail/jail
integration. See README for the explicit opt-in invocation.

The companion opt-in `disposable_weston_delivers_windows_keyboard_events`
and `disposable_weston_delivers_emacs_keyboard_events` tests start fresh
compositor/editor pairs and drive the private upstream `weston_test` v1
protocol. Only registry binding, display round trips and test-seat key
press/release are used; no editor object IDs or decoded editor key commands
enter this path.
Shift+A, released-Shift lowercase b, and Windows Ctrl+Z / Emacs Ctrl+/ travel
through Weston's seat, the actual keyboard keymap/modifier messages, and the
editor's native input decoder. Control queries wait for exact revisions and
text, refusing unexpected extra edits; Save verifies disk bytes afterward.
A compositor round trip orders injection but does not prove editor dispatch,
which is why the separate control observation is required. Reads have an
absolute deadline and a bounded message/event count. Registry strings and
display errors are schema-checked; errors name the object/code/message.
Default decoder tests distinguish schema rejection from a transport timeout.
This is synthetic Wayland keyboard-event coverage, not hardware/evdev,
repeat timing, pointer, clipboard or comprehensive keyboard-layout coverage.

The opt-in `disposable_weston_delivers_pointer_selection_and_menu_events`
test uses the same owned compositor and its test-seat motion/button requests.
It runs fresh pairs with default line numbers on and with line numbers
toggled off via the native Format menu. Text begins at x=32 or x=8,
independently
specified by this fixture. A gutter click must preserve the restored
selection; a later native Edit-menu opening fences its consumption.
At scale one it drags an exact three-byte selection using independent pixel
coordinates, releases the button and moves away, then uses native keyboard
replacement/undo to verify both selection and release behavior. Native clicks
open Edit and Find; read-only control observations fence each modal transition,
and native Escape cancels. Text/revision and saved-byte checks remain exact.
The fixed coordinates and Find's zero-based Edit row eight are an independent
UI expectation; a deliberate layout/menu reorder must update this fixture.
The default timed-request test drives the actual motion/button/click helpers,
checks signed integer coordinates, button choice, nanosecond timestamp rollover
and sync ordering, and refuses trailing requests. No decoded editor pointer
operation or editor surface ID is injected. This is selection/menu
interoperability, not hardware, wheel, touch, clipboard, cursor pixels or
multi-output/scaling coverage.

The opt-in `disposable_weston_transfers_clipboard_between_editor_processes`
test starts two editor clients on the same private owned Weston. Native Cut
passes the editor's current-input gate and publishes a source snapshot;
a subsequent source edit must not change that snapshot. Weston 10 does not
fully validate the first selection owner's serial, so this is not a proof
of compositor-side serial authorization. The newly mapped destination gains
focus, remains empty before Paste, and receives native Paste through Weston's
data-device offer and descriptor transport. Exact UTF-8 text and saved bytes
cover accents, combining marks, supplementary scalars and multiple lines.
Both clients and Weston are reaped; the source stays alive until the
destination finishes. No control Insert or decoded clipboard action bypasses
the Wayland transfer. This is two-editor interoperability, not arbitrary
external applications, clipboard-manager persistence, source-exit survival
or hostile peer/large-transfer coverage.

The safe `control` library now supplies `state`/`text` queries and a
bounded revision-checked editing subset over td-ui's framing and envelope
(`td_ui::control`: the one-frame decoder/encoder, the field and byte
codecs and the two response lines, re-exported here for replay and the
tests). It shares controller snapshots and scalar-aligned text pages with
replay, which runs on td-ui's consecutive-frame runner. The exact
implemented field order, errors, limits and conformance fixtures are
recorded in [CONTROL.md](CONTROL.md). The private Unix listener
publication with descriptor-pinned paths, owner/mode admission and
identity-checked cleanup, and the eight-connection nonblocking transport
with typed bounded UI jobs and five-second acceptance-based deadlines, are
td-ui's `control_socket` and `control_worker`, moved there intact and
specified under "Driving" in [td-ui/DESIGN.md](../td-ui/DESIGN.md#driving);
the editor's `Request` is the worker's `Parse` type. The experimental
`--window --control-socket PATH` adapter now connects read-only state/text
requests, including coarse native modal/job/spelling flags, plus Select
Tab/Range, Insert, Delete, Undo, Redo, Fill Paragraph, Auto Fill/fill-column
setters, Go To Line and whole-window key-profile selection. Literal Find
and whole-document Replace All use the same controller/replay commands with
bounded private text arguments. Find pins the starting selection and
explicitly selects direction/wrapping; neither operation changes native
prompt entry history. Its native `no-match` reply differs from a modal
`unavailable` refusal. Dispatch requires live job admission and target
revision; selection-relative operations pin the directed selection. Native
modals refuse edits without dismissal.
All edits use the ordinary controller, including history, view refresh and
native search/spelling/Paste/repeat invalidation. Its exact
implemented subset, startup/cleanup behavior and two-action-per-turn budget
are specified in CONTROL.md. Native spelling-result pages borrow validated
reports, pin text revision and a never-reused window scan ID, and expose no
partial marks. This also distinguishes a recheck or dictionary replacement
without text changes. Native frame snapshots and held `wait-frame` requests
now implement callback acknowledgement without blocking Wayland dispatch.
Remote Check Spelling invokes ordinary F7 admission and returns a checked
window-local job ID. Native state retains up to 64 ordered historical outcomes,
evicts only terminal rows, and exposes the associated scan ID for result pages.
CONTROL.md defines startup errors, cancellation, completion, eviction and
transport-lifetime semantics. Remote New uses the ordinary controller event,
returns the created tab ID, and preserves existing text and file associations.
It has no revision target or file authority; CONTROL.md pins its non-idempotent
admission and refusal rules. Remote Close Tab, Quit and close-dialog
Cancel/Discard/Save/path are connected, with IDs shared by physical and remote
close and deferred window-close approvals. Remote Open uses the ordinary file
worker and shares the bounded job history with spelling. Completion captures
the exact selected/created tab and revision before later UI actions.
Duplicate Open retains edits and missing files remain unwritten.
CONTROL.md defines OS-byte
paths, admission guards, coarse file failure codes and historical outcomes.
Remote Save/Save As reserve the single file slot with an editor-bound
revision point. The next file poll revalidates it before snapshot handoff;
queued edits fail stale without a write, while later edits cannot change
the handed-off snapshot and remain unsaved. Saved-state acknowledgement and
conflict/new-destination policy stay on the ordinary file/controller path.
Shared historical job rows retain the requested tab/revision; CONTROL.md
defines coarse I/O failures and possible publication despite an error.
Direct Save needs an association and Save As takes an explicit OS-byte path.
Close-dialog Save may instead open the ordinary path entry; an explicit Path
answer queues Save As for the coordinator's target, including an inactive tab
in a window close. Cancel never rolls back accepted saves; queued revision
validation and immutable post-handoff snapshots still apply.
Conflict answers are also connected with fresh IDs from the same dialog
counter. Reload still requires its opaque live permit and an additional
discard question for dirty text, and job outcomes distinguish accepted
replacement, cancellation and failure. Conflict Save As queues the same
explicit-path Save As job. Ordinary Open/Save As/Dictionary path entries also
mint fresh IDs and owner-bound tab/revision points. Remote Cancel/Path answers
validate the point and retain partial entry on refusal. Accepted answers use
the same Open/Save As jobs or a global Dictionary job; dictionary replacement
clears marks without editing documents. Close-driven paths retain the close
ID, and conflict-driven Save As gets a fresh independent path ID. CONTROL.md
defines scope, lifetime, counter exhaustion, reply ambiguity and failure
semantics. Decoded key control now invokes the same native chord handler,
including menu/Find/Replace/numeric/command input. It requires configured,
focused and synchronized real keyboard state plus an exact native input-context
generation and active tab/revision. This prevents a delayed key from silently
acting on changed native input context. File/close/conflict flows refuse all
decoded keys and require their explicit live dialog answers. No synthetic
serial, held key or repeat is created, so Copy/Cut retains its physical-press
requirement; Paste uses only an existing compositor offer. Delivery is not an
operation-completion receipt, and native key-started work has no remote job
row. CONTROL.md pins grammar, generation/availability guards, conservative
counter admission, cleanup and reply ambiguity. Native adapter errors latch a
fatal state and stop further control/drawing before nonzero shutdown, just as
physical input does; a partially written Wayland message cannot be resumed.
Input and redraw generations are separate checked counters starting at one.
Only clock-only caret visibility changes skip input invalidation; clipboard
completion, selection, layout and native prompt/menu/notice changes still
invalidate it. Idle blinks cannot starve input admission. Exhaustion of either
counter poisons both, and frame snapshots/waits keep the redraw generation.
Other context changes can still stale input; bounded progress is not promised.
Decoded pointer press/move/release also pin the input generation and active
tab/revision, require a real pointer enter, and use the shared native
hover/hit-testing path. They do
not move the physical cursor or manufacture its coordinates/serials. A
separate owner-bound remote drag can continue only the controller gesture it
started; physical input and ordinary input cancellation end it. Native modals
refuse pointer actions, so dirty close still requires explicit token answers.
CONTROL.md defines coordinate bounds, gesture lifetime, input/clipboard
cleanup, delivery-only replies and fatal adapter errors. Normalized wheel
frames also pin the input generation and active tab/revision, require pointer
readiness with no menu/modal, and cancel existing input context even for a
zero/clamped frame. Signed bounded row/column deltas use native scrolling
without synthetic serials, cursor motion or shared physical fractions.
CONTROL.md fixes units, grammar, guards, cleanup and delivery-only replies.
Read-only `prompt-state` now exposes full Find/Replace/numeric/command/path
entry values, selected Replace field, target validity, prior numeric/command
refusals and stored feedback. It preserves input, jobs, text and generations,
works without focus/visible geometry, and repeats existing live dialog IDs
atomically with the input token. Each textual response field is bounded to
8,192 UTF-8 bytes before hex encoding; no truncation or new prompt ID is
added. Explicit non-file `prompt-answer` echoes the input token, kind and
validated tab/revision, including the native selection/setting checks.
It accepts whole literal active-field replacement and typed ordinary
actions without focus/geometry readiness, never dispatching a global key
or answering file/close/conflict state. Whole-entry bounds/alphabet checks
precede cleanup. Every accepted answer advances the input token, including
no-ops and ordinary numeric/command refusals; success is delivery only.
CONTROL.md defines exact grammar, admission order, bounds and actions, plus
snapshot field order, empty/stale target meaning, diagnostic-only status
and the private endpoint's disclosure scope.
The complete endpoint below remains the version-1 target; controller
generations are not presentation evidence.

One command dispatcher drives interactive input, menus, replay tests, and
remote commands. A semantic snapshot exposes tab IDs, revisions, text,
cursor/selection, dirty state, modes, pending dialogs, spelling marks, and
viewport geometry. Layout supplies both drawing and hit testing. Testing
must not mutate private fields to bypass validation or file-safety decisions.

Headless replay injects commands, translated keys, pointer events, sizes,
clock advances, and I/O completions, and observes semantic state and pixels.
Keep state transitions pure; filesystem and Wayland adapters return typed
events. Tests cover UTF-8 boundaries, undo/redo and saved revisions, repeated
fill idempotence, spell result invalidation, tab isolation, and errors that
leave the document unchanged. Use real temporary-file tests for save failure
and exact round trips, wire fixtures for fragmented messages and descriptor
ownership, and deterministic pixel fixtures for selection, tabs, wrapping,
spelling underlines, dialogs, and extreme resize/clipping.

`--control-socket PATH` enables remote control. It is off by default, binds
a local Unix socket with mode 0600 under a caller-owned mode-0700 directory,
and has no TCP listener or compositor control dependency. The implemented
publication prerequisite additionally requires trusted ancestors and bounded
absolute paths, as specified in CONTROL.md. Refuse symlinked
socket parents and any existing endpoint, including stale sockets; the caller
removes stale endpoints explicitly. Cleanup checks the owned socket inode
under CONTROL.md's publication trust boundary. A control worker handles
framing and deadlines, sending bounded typed messages to the UI thread;
socket reads and writes
never hold the model lock or stop Wayland dispatch.

Each connection carries one request and one response, then closes. A frame
starts with a four-byte big-endian payload length, followed by exactly that
many bytes, within the one-MiB ceiling. The payload is an ASCII record with
tab-separated fields and no terminating newline. Its first fields are
protocol version `1`, caller-supplied decimal request ID, and command name.
Integers are unsigned decimal with checked conversion, except wheel row and
column deltas, which permit one leading minus under CONTROL.md's bound.
Text and OS path arguments are lowercase hex-encoded bytes; `-` denotes an
empty byte string.
Text arguments must decode to valid UTF-8. Reject missing/extra fields,
unknown commands/versions, bad hex, overflow and truncated frames before
dispatch. A response echoes version/request ID, then `ok`, `error`, or
`pending`; errors carry a stable code and hex-encoded diagnostic.

Version 1 exposes `state`, `clipboard-state`, `prompt-state`,
`prompt-answer`, `text`, `new`,
`open`, `select-tab`, `select-range`, `insert`, `delete`, `undo`, `redo`,
`find`, `go-to-line`, `replace`, `fill-paragraph`,
`set-auto-fill`, `set-fill-column`, `set-key-profile`, `set-line-numbers`,
`check-spelling`,
`spelling-results`, `save`, `save-as`, `close-tab`, `quit`, `dialog-answer`,
`key`, `pointer`, `wheel`, and `wait-frame`. Text mutations and close requests
name a stable tab ID and expected revision. Stale commands return
`stale-revision` without side effects. `state` reports the active tab,
all tab IDs/revisions,
dirty flags, cursors/selections, modes, current dialog, spelling job/status,
and submitted/callback-completed frame generations. `text` takes tab ID,
revision, byte offset and byte limit; it returns a scalar-aligned page and
the next byte offset. Spelling result pages pin both text revision and the
native scan ID; zero discovers an ID only at range offset zero. CONTROL.md
defines their implemented status/count/range fields and 256-range ceiling.

Save and spelling return a job ID with `pending` when work is queued;
`state` supplies completion/error. A queued save pins its expected revision;
if it differs when the worker is ready, the job fails stale instead of
saving unrequested later edits. The implemented handoff boundary is the
next ordinary file poll: it checks the pinned editor identity/revision,
captures the immutable snapshot and submits it without UI interleaving.
Worker scheduling after handoff cannot replace that snapshot. The current
single global file slot is reserved while queued or in flight; the target
ceiling permits at most one save per tab queued/in flight.
File prompts return a dialog ID and its allowed answers; `dialog-answer`
must name that live ID and revision, so a
late reply cannot discard a different tab. `key` and `pointer` use the same
decoded events as the physical adapters; replay tests also supply explicit
clock advances. A synthetic Save or close takes the same prompt/error path.
The implementation's protocol reference lists field order for every command
and response alongside conformance fixtures; it cannot invent additional
authority or a second mutation path.

Every main-surface redraw invalidation advances a checked native window
generation; conservative invalidations may advance it without new pixels.
Coalesced draws may skip generations. `wait-frame N` requires a nonzero,
already issued generation and waits for a committed buffer tagged with at
least N to receive its frame callback. It reports the actual generation and
document revision rendered. It times out after the whole-request deadline.
This acknowledges compositor processing, not physical scanout; image tests
must separately observe the presented pixels. Buffer reuse still waits for
release, independently of a frame-wait response. CONTROL.md fixes the snapshot
fields, held-job/turn budgets, timeout behavior and fail-stop overflow policy.

The control endpoint grants read/write access to all this editor's documents
within its existing authority. It cannot bypass dirty-close confirmation or
file conflict policy: discard requires the live close/reload dialog answer,
and force overwrite is absent. Do not expose arbitrary shell execution.
Sharing control across the jail boundary is a separate explicit grant, not
an implication of `sockets=wayland`.

Host protocol proof must include td-compositor and at least one independent
Wayland compositor with its real keymap. Distinguish headless model tests,
fake-server protocol tests, independent-compositor tests, and the full td
jail/image oracle in every readiness claim. A new standalone crate joins
td-builder's automatic cargo test/clippy gate and commits a `Cargo.lock`
listing itself and, at most, the sibling roster crates it depends on by
path. Target recipe/image work also owes the profiler contract.

## Not built

GPU editor rendering waits for the graphics producer and the jail and
compositor prerequisites. It must be validated against the same scene
operations and image oracles as the reference renderer.

More keyboard layouts, grapheme/IME editing, language-aware filling,
multilingual spelling and mail submission are outside version 1. They need
new concrete contracts when requested; implementing agents do not expand
the initial profile implicitly.
