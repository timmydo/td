# td-pdf-view

td's PDF viewer: `td-pdf-view FILE`, run on a host, shows a document's
pages in a td-ui window, each tile painted on a render thread by
td-pdf-paint (td-pdf-paint/DESIGN.md), the library that holds the
painter and the view. This document states the program. td-mail opens
a PDF attachment in it, and td-web a PDF it does not show (its
`Ctrl+O`), on a host, finding it beside their own file where
`./install-apps` puts them (td-ui's `viewer`, td-pdf/DESIGN.md §8.5).
On td it is the `pdf` application, under its own account with its
document intake on: its launcher card starts it waiting, and the desktop
portal hands it what the person gives it on the compositor's open-with
card (td-pdf/DESIGN.md §8.5 states the package, jail and boot evidence).
Links remain on the roadmap (td-pdf/DESIGN.md §8.4).

## 1. Scope

The program opens the one document it is named, or reads standard
input, or, with its document intake on, the copies the desktop portal
hands it in its own handoff directory. Beside them it reads `/proc/meminfo`,
for how large a document it takes ("Memory", below), and nothing else of its
own: the pinned faces, its theme and the compositor are td-ui's to find
(`face_file`, `theme_file`, `wayland::endpoint`). It runs no program and
follows no link. `tests/confinement.rs` holds its sources to that: of
its own, only `main.rs` names the filesystem; the td-busd sources it
mounts for the intake (the bus client, codec and portal intake) reach
the session bus's socket and read `/proc/self` alone. It holds the
manifest to td-alloc, td-pdf, td-pdf-paint, td-primitives and td-ui, with
td-test-compositor under test alone.

## 2. The program

`td-pdf-view FILE`, or `-` for standard input, reads the document whole
into storage charged to the document's budget, refusing it past an eighth
of the machine's memory ("Memory", below), its room doubled as it fills
but never past that; hands it to the render thread and waits for it to open: a document
that does not open is refused on standard error, naming the file,
before any window, the program ending with exit status 2 (td-ui's
`viewer::REFUSED`) so a program that started it can open the file
another way; any later failure ends it with 1. Then it connects to the
compositor the environment names and runs td-ui's widget window, with
its pinned monospace face for the window's own text.

**Passwords.** Supported encryption (td-pdf/DESIGN.md §8.6) can
open a window before the document opens. The renderer tries an empty
password first. A password refusal leaves the renderer waiting. A
handed file leaves the previous document open until authentication
and layout succeed. The window titles the prompt with the file name,
masks typed characters and sends one attempt at a time on Return.
Backspace removes one character. Ctrl+U and loss of focus clear input,
and Escape cancels the opening. An opening error after authentication
is reported like any other handoff failure. With no previous document or
intake the program reports it on standard error and exits with status 1.
This ordinary window takes no password
from arguments, environment, search or clipboard. The password buffer
holds up to 127 UTF-8 bytes and is cleared on drop, on a best-effort
basis. It expects prepared text and does no SASLprep normalization.

The renderer charges the input length of each round of ISO 32000-2
Algorithm 2.B to opening work, at most 287 rounds of 15296 bytes per
hash. The document format chooses both the hash and the number of
rounds from intermediate results. Password verification as a whole
is variable-time. The viewer disables clipboard copy when user
permissions exclude copying.

**The render thread** owns the document's bytes and the `Document`
over them until the program ends or a handed document replaces it. It
opens the document and lays out
its pages within `OPEN_WORK` (2³² units of td-pdf's) and tells the
window. Once the window asks for its first job, it reads td-ui's pinned
Noto Sans, Noto Serif and JetBrains Mono regular faces for unembedded
fonts, saying on standard error, once each, which it cannot find (and
for Serif and Mono, that Sans stands in), so a window that never opens
reads none. It paints one tile or reads one page's text at a time.
Closing the document cancels its job and joins the thread. The window and it meet in
one mailbox under the window's budget (`BudgetShared`). The window
asks for one job, can cancel it at any time, and takes its answer
before asking for another. A job cancelled before the thread takes it up is
refused before anything is charged for it.

**Display lists.** The thread paints a tile from its page's display
list (td-pdf-paint/DESIGN.md §4), playing the page into one the first
time a tile of it is asked, so the page's content, fonts and images
are decoded once however its tiles pan and zoom. It keeps the lists
of up to `MAX_LISTS` (16) pages under `LIST_BYTES`, the one used last
kept longest: a new page's list, once played whole, lets the oldest go
when sixteen are kept, so a play cancelled or that td-pdf refuses lets
none go. A list its own budget refuses lets every other go and is
played again, once: a play so refused cannot say how much room it
needed, and letting the oldest go one at a time would play the page
again for each. The cost is that pages still in view are played again
at their next tile. A page whose list does not fit alone is painted
from the document, tile by tile, as before, and remembered (the last
sixteen such) so it is not played into a list again; its first tile
plays it up to three times, twice into a list and once to paint. A
play cancelled or that td-pdf refuses stops the tile, as a paint does,
and keeps no list.

**The window** asks for the first tile shown that it does not hold, top
to bottom and left to right, after every move and every tile done, and
sets the cancel flag when the tile it asked is no longer shown, so a
scroll or zoom stops the work it made moot. A tile cancelled is
dropped and asked again if it is shown again; a tile refused otherwise
is said on standard error, naming its page, and kept as refused so it
is not asked for again at that zoom. Painted tiles are kept up to
`MAX_CACHED` (64), charged to the cache's budget as they are painted.
A tile is asked for only once there is room for it among the tiles not
shown now, the one shown least recently let go to make it: a tile in
view is never let go for another, and a viewport showing more tiles
than the cache holds has as many painted as it holds and asks for no
more, rather than painting and letting go in turn. A frame
is the window's chrome, each page shown as white paper, and each tile
held drawn over its page as a picture; a page whose tiles are still
being painted shows its paper. The title is the document's name and
`page N of M`, N the page under the viewport's middle, or `no pages`;
with no document, `td-pdf-view` and `no document`.

**Documents the portal hands it** (td-pdf/DESIGN.md §8.5, "Open
with"). With `PDF_DOCUMENTS_FROM=portal`, as td's `pdf` application
sets it, and no other value, the program runs with no file named too,
its window waiting with no document, and its document intake
(`intake.rs`) runs over the portal intake td-busd's source keeps
(`portal_intake.rs`), as td-web's link intake does (td-web/DESIGN.md
§7): it holds `org.td.pdf.p<pid>` under its `org.td.pdf.*` grant, else
`org.td.pdf.u<unique>`, and takes `Open(ss)` at `/org/td/pdf` on
interface `org.td.pdf` from the present owner of
`org.freedesktop.portal.Desktop` alone, asked on each call, so neither
another application nor the login user's unjailed processes can hand
it a document. The call names a copy as the portal makes one, its
subdirectory lowercase hexadecimal, a dash and lowercase hexadecimal,
and its name the handoff's alphabet in 1 to 128 bytes with no leading
dot; anything else is refused before the portal is asked about. The
call's answer says the document was taken, not that it opened: at most
four wait for the window, which may not have connected to the
compositor yet.

The window takes one each turn and opens it on a worker of its own, so
neither reading nor opening an untrusted document holds the window;
it takes no other until that one has opened or failed. `main.rs` reads
the copy under `/home/td/Opened`, td-pdf-view's handoff directory in
its jail, and only there: it opens the subdirectory as a directory
without following a link and the copy through that held descriptor
(`/proc/self/fd`), read-only, without following a link or waiting on a
FIFO, so a link swapped in for either after the checks is never
followed; the copy must be a regular file, and is read as a named file
is. A document that opens replaces the one shown, whose render thread
is let go (joined on the window's thread, stopping at its next
primitive) and whose tiles go with it, and its name titles the window;
one that does not leaves the shown one, and why is said in full on
standard error and in the bar at the window's foot until the next key or
press: unsupported encryption, no PDF, damaged, too large or complex, unreadable, no
memory, or no worker to open it. The bar's words are the window's own,
never the document's or its name, and each says it is of a document not
opened, since another may be shown. A page whose tile the painter
refuses is said there too, unless the bar already says something.
A window with no document and no intake has nothing to wait for: none
is made when the intake does not start, and one whose intake goes with
nothing shown quits, ending with a failure. Without the setting, a
program run on a host
takes nothing from that host's bus.

Keys, as td-ui's keymap spells them: the arrows and `h`, `j`, `k`, `l`
scroll a line (48 pixels at scale one); `PageDown` and space, and
`PageUp` and `Backspace`, a viewport less a line; `Home` and `g` go to
the top, `End` and `G` to the end; `n` and `p` (`C-PageDown`,
`C-PageUp`) to the top of the page after or before the one at the
viewport's top, so a turn back undoes a turn on; `+` and `=` (`C-+`,
`C-=`) zoom in, `-` (`C--`) out, `0`, `w` and `C-0` fit the width; `q`,
`C-q` and `C-w` quit. The wheel scrolls by lines. F1 shows the controls
in td-ui's key list, spelled as `td_ui::keys::check` requires, which a test holds.

**Find and copy.** `C-f` starts a new search. Type or paste (`C-v`)
up to 256 scalars, erase one with Backspace or clear with `C-u`. Pasted
whitespace displays as spaces. Searching starts once the query has a
non-whitespace character so a match always covers a glyph. The
viewport shrinks to leave room for the query and match counts. An ellipsis
means the search continues, a plus means it reached 10,000 matches,
and "incomplete" means at least one page could not be searched.
The first match is selected as it arrives unless the person has moved
on. Return moves to the next match, Shift+Return to the previous, wrapping
among the results so far.
Escape closes the row, keeping the marks. F3 and `C-g` step even with
the row closed, backwards with Shift. Escape on the page clears the
marks and selection, or quits when neither remains.

Drag from text to select on that page in either direction. Drag from
blank paper or hold Control when pressing to pan. `C-a` selects all
text on the current page, requesting its text first if needed.
`C-c` offers the selection, including a selected match, through td-ui's
budget-owned clipboard. The window reports a refusal, including a
selection over 1 MiB, without splitting
the text or clearing the selection. A new document clears the query,
matches, selection and page text. Scrolling and zooming preserve them.

The render thread takes text from a kept display list, otherwise it
plays the page into a text device with a tile's scratch and work
limits. A newly needed tile preempts that work. The window searches
one page per turn, in document order. Matches are non-overlapping,
stay on one page and use single-scalar lowercase with each whitespace
character treated as a space. The original UTF-8 byte ranges name both
selections and matches. Highlight blending costs at most twice the
surface area per frame.

Text follows the PDF's drawing order, including invisible OCR text.
The reader uses the page transform at one point per pixel and the
glyph advance before extra spacing. A gap over a fifth of an em along
the baseline supplies a missing space, a change over half an em across
it a newline. A glyph's selection box uses its advance and an estimated
ascent and descent of 0.8 and 0.2 em, clipped to the page. A replacement
span associates all its boxes with the same text if any box is visible
on the page. These are approximate
boxes. Text can differ from the visible ink, particularly for clipped
or covered content, and columns can be interleaved in drawing order.

**Memory**, each a budget of its own:

- the document's: its bytes and 512 MiB for its object store
  (td-pdf/DESIGN.md §2). The program's own document is read to an eighth
  of the machine's memory, at least 256 MiB and at most td-pdf's 1 GiB,
  and a larger one is refused with that figure; one the portal hands
  over to 256 MiB, above the portal's own bound, so that
  `HANDED_BYTES`, 768 MiB, holds in the application's memory limit;
- each tile's, a fresh 512 MiB: td-pdf's interpreter and content
  streams decoded within a 16 MiB limit, reckoned at eight times it
  (td-pdf/DESIGN.md §2), the painter's (td-pdf-paint/DESIGN.md §3), and
  the pictures: an A4 page scanned at 600 dots an inch in colour and
  kept without loss takes 452 MB, and a larger picture is left blank;
- the cache's, 65 MiB: each tile's pixels, at most a mebibyte, charged
  as it is painted and returned when the window lets it go;
- the lists', 128 MiB (`LIST_BYTES`): the pages' display lists, each
  page's paths, image pixels, glyph programs and text, and the lists'
  bookkeeping;
- the window's, 64 MiB: the layout (24 bytes a page), the title and
  the mailbox, query and clipboard offers. Each page of text and boxes
  has a 2 MiB child budget. The cache keeps ten pages, reserving room
  for the first eight in view, the selection and the page being searched.
  One more can be in flight. Folded search strings and matches share
  another 2 MiB child. A handed document's bytes and store a fresh document's
  budget and its tiles a fresh cache's, the shown document's let go
  once it opens, so two are held only while one opens;
- uncharged: td-ui's window buffers, its pinned faces and their
  atlases, the three substitute faces' bytes as td-ui reads them, and
  the threads' stacks.

Work: 2³⁴ units of td-pdf's and 2³⁴ of the painter's for each tile; a
page played into its list spends td-pdf's for the tile that asked it,
each play its own allowance (up to three for an unfit page's first tile),
and a tile painted from a list spends only the painter's.

Not yet: tiles of the zoom before are not scaled while a new zoom's
paint, so paper shows meanwhile; a page whose list does not fit plays
its content again for each tile, fonts and images included; and what
a page met and did not draw, and the primitives the painter skipped,
are not shown to the person.

## 3. Tests

The render thread's own tests ask it for a tile and hold the picture
to the page, cancel one and ask it again, and refuse a document that
does not open. Its lists: a page asked twice is played once and the
list kept; a tile is painted from its page's list; the list used least
lately goes first; a play cancelled lets none go; a list refused is
played again, alone, once the others go; and a page whose list does
not fit is painted from the document and remembered, the last sixteen
such. The program's read holds a document to its limit and its room to
it, and says why it refused when it has room to; its key list is made
under its admission or not at all, and spelled as td-ui checks.
`tests/refusal.rs` runs the program on a file that is not a PDF and on
one that is not there: each ends with `REFUSED`.
`tests/control_process.rs` runs the program under the real headless
td-compositor (`native-compositor-tests`): its toplevel maps, and its
captured pixels show the page's two colours where the view lays the
page at the window's size, and the window's chrome beside it. A search
in an invisible text layer tints
the match and the compositor sees the window's clipboard offer.
