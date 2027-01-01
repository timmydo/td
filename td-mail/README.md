# Mail (`td-mail`)

`td-mail` is a Rust mail client (MUA) for reading and triaging email over JMAP, in a td-ui window: mailboxes, messages and threads as lists, a message read in td-ui's editor pane.

## Goals

- Fast, keyboard-first email workflow in a window on td's compositor: lists to move through, a document view to read in, an action bar for the pointer.
- Composition in place: a draft is edited in the window, in td-ui's editor pane, and retained as a file.
- Clear separation of concerns: `td-mail` reads/manages mail; message submission is the server's, through JMAP, so td-mail encodes no MIME and speaks no SMTP.
- Scriptable automation through a JSON-over-stdin/stdout CLI mode.

## What td-mail Does

- Connects to one or more JMAP accounts.
- Lists mailboxes and emails, opens message view, and shows threads.
- Shows HTML mail as a styled page, with the pictures it carries in its own parts, fetching nothing else it names.
- Supports read/unread, flag/unflag, move, archive, delete, and mailbox-wide mark-read.
- Supports compose/reply/reply-all/forward draft generation, and sends a draft through the account's JMAP server.
- Supports optional mail rules and retention policies.
- Provides `--cli` NDJSON mode for integrations and automation.

## Searching a folder

In a message list, press `s`, enter a search, then press Enter. Escape
cancels entry; Escape after searching clears the active search. The title
shows the active query. Searches go to the account's JMAP server with the
current mailbox and date filters, and pagination retains those filters.
Matching behavior depends on the server; td-mta supports case-insensitive
substring terms and quoted phrases across its documented searchable fields.
When td-mta advertises its partial-search capability, td-mail opts in for text
searches. Malformed or unsupported messages may be skipped, while known matches
remain visible with a persistent `Results incomplete` warning and skipped count.
An empty partial result does not mean the folder has no matches. Pagination
retains the warning; filtered results never replace the complete folder cache.
The CLI's `query_emails` and `triage_suggest` responses include `search_skipped`
and `results_incomplete`. Skips are also logged without message contents.

Without that capability, interpretation failures retain the server's strict
behavior. Corruption, database failures and exhausted work/deadline limits
remain explicit errors even with partial search; they never become empty or
partial successful results.

A server that offers it, as td-mta does, answers a long search in steps. The
list shows what was found so far and the title says `searching, N found so
far`, while td-mail asks on until it has a page. Found messages can be read
meanwhile, `l` asks for the next page and Escape ends the search. If the search
stops with an error, as when the connection is lost, what it found stays, and
`l` goes on from there. Reading, marking, moving and deleting messages and new
mail leave the search where it is; `g` and running the folder's rules begin it
anew, and leaving the folder ends it. A list found in more than one step is not brought
up to date when mail arrives or td-mail is idle; `g` searches again. The CLI
waits until it has the page it was asked for.
A server may leave out the number of all results when counting them takes too
long; the title then has none.

## Reading attachments

Press A or click Attachments in a message to open its attachment list.
Each row shows the filename, content type and size. Use Up/Down (or
j/k or n/p), the mouse wheel, PageUp/PageDown, or Home/End to select any
attachment, including attachments numbered 10 and above. Enter or Open
saves the selected attachment to the downloads directory
(`$XDG_DOWNLOAD_DIR`, else `~/Downloads`) under its name and opens it
with `$OPENER` (td-open on td, which shows a picture in the photo
viewer); a PDF (declared one, and with `%PDF-` in its first 1024
bytes) opens in td-pdf-view instead where `./install-apps` put that
beside td-mail (td-ui's `viewer`) and td-mail is not on a
`WAYLAND_SOCKET` descriptor; should the viewer refuse it (an encrypted
PDF) or not start, it goes to `$OPENER` after all. Clicking a row does
the same.
A file of that name is never replaced: one holding the same bytes, as
when the same attachment is opened again, is opened as it is, and beside
any other the attachment is saved as `name-2.pdf`, `-3` and so on. One
whose name is only dots or spaces, or empty, is saved as `attachment`.
Escape, q or Cancel returns to the message.
Number keys do not open attachments. Attachments that are pictures are
also shown in the message itself, and a click on one opens it the same
way ("Attachment pictures").

## Dates

A message's day in the lists, and its date and time when it is open, are
local ones, by `/etc/localtime`; the server keeps them in UTC. A stamp that
cannot be read as a time is shown as it came. Retention rules count UTC
days.

## Attachment pictures

A message's attachments that are pictures are shown below it, each
under its name, without downloading them: fetched from your account's
own server when the message is opened, one at a time, as its `cid:`
pictures are ("HTML mail"), and laid by td-mail's own page under a
second rule below the message, which the message's HTML and styles
cannot name, restyle or draw over. Each is drawn within the body's
width and 20 em high, a larger one fitted down, so a photo is seen whole
and several share the message's terms.

An attachment is one of the types td-picture reads (PNG, JPEG, GIF,
WebP, AVIF or SVG) of at most 8 MiB, an SVG of at most the 1 MiB td-svg
reads; a blob attached twice is shown once. A JPEG is decoded within
8 MiB of working memory, at the largest of td-jpeg's half, quarter or
eighth scales that fits it when its own size does not, so a 12 MP phone
photo is decoded at a quarter of its size; another format is held to
the message's 24 MiB term. A PNG that is not interlaced is decoded
there at half, a quarter or an eighth of its size, the largest that
fits, when its own does not, its rows read as they come and never held
whole (td-png's reduced decode), so a 1920x1080 screenshot is shown
whole and a 2560x1440 or 3840x2160 one at half. Its compressed data
is held once, at its own length, while it is read, so a PNG up to the
8 MiB attachment bound is not refused for its size on the wire: a
1600x1700 one that hardly compresses, about 7.8 MiB, is shown whole.
An interlaced PNG, a GIF, a WebP or an AVIF past the term is not
shown. They are listed from the message's own list of its
attachments, never from its HTML. At most 16 are asked for, after
the `cid:` ones its page names, which are known once it is first laid
(while it is shown, none is asked for before), and counted apart from
them, those the page names not counted, so inline images crowd out no
photo; they share the message's 24 MiB term
with the `cid:` ones: one that does not come, as
when offline, or does not decode or fit, leaves its name over an empty
place. A click on a picture shown below the message opens its
attachment at its own size, as A and Return on it do ("Reading
attachments"); a click on its name, on a picture the message's HTML
shows, or with Shift held, does not.

A message shown as its HTML page shows below it the attachments its
page does not show itself, by an `img` naming its `cid:`; until the
page is first laid, all of them, and it is then made again without
those it shows, where it was read. A message shown as its text (a plain part,
or HTML shown as text with h) shows them all, the ones its HTML names
by `cid:` included, and is then itself laid as a page: td-mail's text
page of the same text, above the attachments, scrolled with them by the
reading keys, the page keys and the wheel. Select and copy its body
as in HTML mail. The i key hides the pictures and shows the message
in the text pane. Press i again to bring them back. On an HTML page,
i hides only the pictures below it. Another message
opens with its pictures shown. The status row offers i when a message
has pictures to show below it as it is shown: none when its HTML page
shows them all. A text page shows the first 512 KiB of the text,
as an HTML page does of its HTML, and the status row says when the rest
is not shown.


## HTML mail

The message view shows HTML as a styled page, laid out by td-page,
td-web's page engine, when the body it shows is HTML: a message whose
only body is HTML, or one whose plain part is shown and whose HTML is
asked for with h (or HTML in the bar). The page is the HTML part, with
its `style` elements and `style` attributes, and the pictures it names
among the message's own parts: an `img` whose `src` is a `cid:` URL
naming a part's Content-ID shows that part, fetched from your account's
own server once the HTML is first laid, one at a time. That fetch, and
every redirect it follows, keeps to the origin (scheme, host and port)
of the account's `well_known_url`: a download URL elsewhere is not
asked, and a redirect to another origin is refused before any request
goes there, so that picture is not shown; an attachment's picture
("Attachment pictures") is fetched so too. A server whose downloads
live on another host shows no pictures; attachments still download.
Only the `img`s of the page laid (to td-mail's input limit), as
td-page lists its pictures, are read for those URLs: a `cid:` URL
anywhere else, in an inline `<svg>`'s `<image>`, a `url()`, a link or
the text, is never asked for and takes no place. At most 16 are asked
for, each an image part of a type td-picture reads (PNG, JPEG, GIF,
WebP, AVIF or SVG) of at most 2 MiB, 8 MiB for one among the
attachments, which is fetched and decoded as an attachment is
("Attachment pictures"), an SVG of at most the 1 MiB td-svg reads.
The message's pictures share one 24 MiB term, which each decoding's
reckoned peak (td-picture/DESIGN.md) must fit beside those already
kept: a JPEG, or a PNG that is not interlaced, whose peak at its own
size is past the term is decoded at the largest of td-jpeg's half,
quarter or eighth scales within it, and drawn soft at its own size; one
past the term at every scale (a large progressive JPEG keeps its
coefficients whole), another picture past it, or one past what the
others left, is not shown. One that does
not come, as when offline, or does not decode, leaves its place as the
page lays an `img` without one; it is not asked for again while the
message is open. A picture that comes lays the page out again where it
is read, its focused link kept. No sheet, picture or font the HTML
names elsewhere is fetched, so opening a message reaches no server but
your account's.

A part is read as its declared type says, never sniffed as SVG: one
declared `image/svg+xml` is painted by td-picture (td-picture/DESIGN.md,
"SVG pictures are painted"), and markup declared a raster's type is no
picture. An SVG is painted at its natural size at the window's scale,
as an image (a drawing with no viewBox fitted as if it had its own
size's), and laid at that size as a raster is: a box of another size,
by the HTML's `width`, `height` or style, or a drawing with a ratio
alone laid filling its width, is fitted from those pixels and drawn
soft, and so is one shown after the window moves to another scale; it
is not painted again at the box, as td-web paints one. Each attempt at
a part spends at most 64 Mi of td-page's units of work, all its
attempts 128 Mi, and the message's SVG parts together 192 Mi (td-web's
bounds); a part past them is painted lower or refused, its place left
as a picture that does not decode. A message's SVG parts are read to
4 MiB of their bodies together and within 16 Mi of td-svg's work: a
part whose size is past what is left of the bytes is not fetched, a
body come past it is not read, and one whose reading reaches what is
left of the work is refused. Each is charged the work its reading
spent, refused or not, so a broken part costs only what reading it
took; none is fetched once the work, or the 192 Mi, are spent. Moving
to another message stops the painting once that message's body comes
and its pictures replace these, not at the key that moves. An SVG
reads no other document: td-svg resolves no reference but `#id`
within it and draws no `image`, so an `<image>`, a
`<use>` or a `url()` naming anything elsewhere, a sheet's `@import` and
a font are neither fetched nor drawn, and opening a message still
reaches no server but your account's.

An `<svg>` written in the HTML itself, an inline drawing, is laid as a
replaced box at its `width` and `height` attributes, SVG lengths read as
td-svg reads its own size (`20px` is 20, `1em` 16 and `72pt` 96 CSS px,
and `20abc` or a percentage none, its size then td-svg's own), or its
style, and none of its text is laid; it is painted as td-web paints one
(td-web/DESIGN.md §10, "Inline drawings"), on the page thread, once the
page is first laid and before any part is asked for: written out of
the page's tree, painted by td-picture in its box's color (its
`currentColor`) at the box that layout gives it at the window's scale,
a width alone given its height by its ratio, and the page laid again
with them all at once. They share the message's SVG bounds with its
SVG parts: each is charged its markup's length of the 4 MiB, its
reading of the 16 Mi and its painting of the 192 Mi, each attempt and
all of one's held to the parts' bounds; one past what is left is not
read and charged nothing, and is left blank, with no frame. One with no
box, as one hidden, is skipped. One laid first with no box of an area
comes back measured only (td-picture/DESIGN.md), its size or ratio
kept, and the page laid with it gives it its box: one with no size
lays 300 by 150 CSS px, as browsers lay it, and one with a viewBox
alone fills the width at its ratio. It is painted once more at that
box, under what is left of the same bounds, its measuring having spent
only reading, before any part is asked for. One whose box still has no
area, or whose painting those bounds refuse, stays blank; none is
painted a third time. One painted is not painted again at another
box, as after a resize or at another scale: it is fitted from its
pixels as an SVG part is. Each takes
one of td-page's 128 picture places (td-page/DESIGN.md §6), not one
of td-mail's 16, which are the fetches', and nothing it names is
fetched: like an SVG part's, its `<image>`, `<use>` and `url()` reach
no other document, its own parts' `cid:` URLs among them.

Above the page, under a rule td-mail draws, is td-mail's own text of
the headers and attachments, a document of its own: the message's
styles cannot restyle or hide it, and nothing the page lays out, however
far up it places it, is drawn over the head or the rule. The page can
still show text that looks like more headers below the rule; the rule is
where td-mail's own text ends. The head and the page scroll as one, by
the reading keys, the page keys and the wheel, so a head of any length,
with v's raw headers, is read in full. For a message whose only body is
HTML, h moves between the page and the text rendering; with a
plain part, between that part and the page; another message opens as
its page again.

Drag to select text in the message body, double-click a word or
triple-click a paragraph. Shift-click outside a link or use Shift with
the arrow keys to extend the selection. Ctrl+A selects the whole body,
excluding the separate headers and attachment list. Ctrl+C copies the
selection as plain text to the clipboard and keeps it for pasting into
a draft with Ctrl+V. Escape clears the selection. Scrolling keeps it,
and dragging past the window's reading area scrolls the message.
A new page starts with no selection. See td-page/DESIGN.md, “Page
selection”.

A page's links open in the configured browser, outside td-mail, and
nothing opens that the status row has not named first. The link under
the pointer, else the focused one, is highlighted when no text is selected. Its target
leads the status row, over any note: where it really goes, as td-url
reads its `href`, not the text it shows, a host too long for the row
shown by its end alone, after an ellipsis. Clicking the named link
opens it on release, with or without Control. Dragging from it selects
text without opening it. A click on another link names it and the next
opens it. l and L focus the next and previous link, scrolling it into
view, and until the pointer moves the row names the focused link, not
the one under a pointer at rest; Return opens the named link, once
however long it is held, and Escape lets the focus go. With Shift held,
a click and Return use the other browser configured by
`other_browser` under `[ui]`, else `$OTHER_BROWSER`, which td's mail
package sets to `td-open --with web`, so a link opens in Firefox by
default and in td-web with Shift. To make td-web the default there, set
`browser = "td-open --with web"` and `other_browser = "td-open"`. With
no other browser, or `other_browser = ""`, Shift opens nothing and the
status row says so. The portal hands a link only to a browser already
running, so with no td-web window open, Shift's link goes nowhere; the
status row says only that the opener started. An `http` or
`https` link opens, its fragment kept when it is printable ASCII
without a backslash; a relative link, `//host` included, opens only
against the message's own absolute `<base href>`, since a message has
no address of its own; a link of another scheme (`mailto`,
`javascript`) or one td-url refuses, a host outside ASCII say, is not
opened and the status row says why. A
link td-mail's own head names is text, not a link. b's list, which the
text rendering makes, still lists every URL; the digits that open a
numbered link directly do nothing over a page, where the numbers are
not shown. The page does not scroll across.

A page is made within a 32 MiB budget (`ui::page::BUDGET`). One past it
steps down td-page's ladder: without its styles, then as its text, and
at the least as td-mail's notice. HTML past the 512 KiB input limit is
cut at it, as the text rendering cuts it. The status row says which of
these happened, the limit, and that h shows the text rendering. A page
is made on td-mail's page thread, never the window's ("Memory"), when
its message, the body's size or its scale changes, the window showing
the status row's `Laying out the HTML` until it comes, and is let go,
or its making cancelled, when the message view's body is anything else
and before any text of a message is rendered: the view's own again for
h or v, a reply's or forward's quotation, and a reply the list was
asked for, which opening a message drops. Under a draft composed from
scratch, which renders nothing, the message view keeps its page. A
page refused outright is said in the status row and not tried again
until the message, the body or the scale changes. The CLI uses the text
rendering.

## Deleting for good

d moves a message to the deleted folder. D, on a message in that folder,
deletes it for good, and X on the folder list deletes at once all the mail
the `[retention.NAME]` rules no longer keep. Neither can be undone, so each
asks first: y deletes, and n, Escape or Return keeps the mail. A message
no longer shown in that folder when y is pressed is kept, and so is one that
another device has moved out of it: td-mail names the state it saw the
message there in (`ifInState`), and the server deletes nothing in a later
one. The same holds for a deletion made offline once it is sent, and for
each message X deletes: X says how many it kept. x lists the mail that X
would delete, also as the answer to its question. D elsewhere, and X
without a rule, only say so.

## Local drafts

Compose, reply and forward retain `.eml` drafts in
`$XDG_STATE_HOME/td-mail/drafts`, falling back to
`$HOME/.local/state/td-mail/drafts`. Only absolute state/home paths are
accepted; an empty or relative state setting falls back to HOME. Runtime
storage is not used, so logout does not intentionally discard a draft.
Missing directories are created private; an existing draft directory must
already be private and must not itself be a symlink. Files are mode 0600.
These checks are not protection against a hostile ancestor-directory owner.

The retained file is then opened in the window, in td-ui's editor
pane, editable, with paragraphs filled as they are typed below the
`--text follows this line--` line (M-q fills one again; the headers above
it are never wrapped, so a long Subject or To stays one line, and M-q does
nothing there or in text with no empty line between): C-s writes
what is in the window over the file, whole or not at all (a private
sibling is written and renamed over the draft, so a write that fails
leaves the draft as it was, and a symlink put at the path is replaced
rather than followed), and C-w closes the draft, asking first when it
has unsaved changes (y saves, n keeps the file as it was last saved,
Escape returns to it); the Save and Close labels do the same. Closing
the window with an unsaved draft asks the same question: a save or a
discard closes the window, and Escape keeps it, so nothing typed is lost
to the close and a save that fails is shown, not skipped. What is typed
is also written to the file five seconds after typing pauses, at least
every thirty seconds while it does not, and when the window ends without
a close, so a crash, a killed program or a power cut loses the last
seconds at most. This is not a save: the draft still counts as unsaved,
and n puts back the text last saved with C-s, or the draft as it was
opened. When that cannot be written, the draft stays open and the status
row says why; a draft that cannot be kept while typing is said there
once. While the window holds a draft the file is its own: an edit made to
it elsewhere
is overwritten by the next save. A draft larger than the document view's
ceiling (16 MiB) is retained but not opened, and the log says so. A draft
that cannot be written or read back is said in the status row. Cut,
copy and paste are C-x, C-c and C-v (C-a selects all): a
selection made in any text, a message's view or an error's, is copied to
the system clipboard and kept in td-mail's own kill ring, a cut one too.
With no selection in a draft, Copy or Cut takes the caret's whole line;
read-only message and preview views still require a selection. A paste into a
draft takes the system clipboard's text when it has any, and the kill ring's
otherwise. The clipboard's text arrives a moment later, into the draft it
was asked for while that draft is still the one
being edited; closed, under its save question or replaced by another
draft, it goes nowhere. A pasted carriage return is a line end, and any
other control character but a tab is left out. A refused copy or paste (a
selection past the clipboard's 1 MiB ceiling, a paste still arriving, a
paste that failed
or was cancelled) is said in the status row until the next key; a held
key repeats the kill ring's copy or paste only, never a cut; and a compositor
without a clipboard leaves the kill ring as the whole of it, silently. Nothing
here deletes the draft or its attachment sidecar, and the log records
both paths. D on the mailbox list (the Drafts label) lists the drafts
retained and, after them, those sent to `sent` beside them, each newest
first, with its Subject, To and when it last changed. Return, or a
press, on a draft reopens it in the window to edit, with its attachment
sidecar when it has one, so Send and Attach work as on a new draft; on a
sent one it shows the file as it was retired, read-only. g reads the
directories again, as closing a view over the list does, so a draft sent
meanwhile is listed as sent, the selection kept on it. Only regular
files named `td-mail-draft-ID.eml` are listed, the newest 1000 of the
first 8192 names read from each directory (the status row says when it
cut one short), and a directory that cannot be read is named in the
status row. A draft with a send on record that has not settled (its
`.lost` record is beside it: an answer lost, or a send that went before
the retire) is marked `send unsettled`, and the status row says that its
next Send asks the server first and, when that send went, sends none of
the edits made since. The same file can also be opened with an editor or
file manager; delete it explicitly when no longer needed. The matching
`td-mail-att-ID` directory belongs to `td-mail-draft-ID.eml`: keep it
while the draft needs its attachments and remove it separately when
discarding that draft. Moving only the `.eml` file does not move or
rewrite attachment references. Nothing expires a draft.

## Attaching

C-S-a, or the Attach label, opens a finder over the draft on the
folder a file was last attached from, else `$HOME`: Return opens a
folder or attaches the selected file, C-Return attaches it too, a
second press on a row attaches that file, Backspace on an empty filter,
M-Up and `^` go up, typed characters filter the names, and Escape
closes the finder with nothing attached. It lists the folders and
regular files td-mail can read (in its jail its state directory and the
Downloads grant, on a host everything), leaving out names beginning with
`.` until C-h shows them (C-h again leaves them out, the folder
listed again with the filter cleared and the selection kept, the status
row saying which; the choice holds for the next finder while td-mail
runs), folders first and each sorted; a folder of more than 4096 of them
shows the first 4096 in that order, and one of more than 65536 entries
is read that far. A file past the fetch service's 32 MiB request bound
is shown dimmed and cannot be chosen, since it could not be sent. The
file chosen is copied by the backend, off the window's thread, into the
draft's `td-mail-att-ID` sidecar, made private beside the draft when it
has none, read as the send reads an attachment (a regular file, not
blocking, to a byte past the bound at most). When connected the bound is
also what the account's server takes (its `maxSizeUpload`), so a file it
would refuse at send is refused at attach instead, the reason in the
status row and nothing copied; while the connection is still being made,
the copy waits for it, so that it knows the limit, and a copy queues
behind the backend's work in hand. While the copy is made the draft can
be edited but not sent, closed (the window's close included) or attached
to again, and when the tag goes in the caret and any selection stay with
the text they were on (a caret where the tag goes keeping to its own
line, and a range ending there staying before the tag). The copy keeps
the file's name, cleaned to one path component a tag can carry, with
`-2`, `-3`, … before the extension when that is taken, the tag then
naming it for the recipient as the file was. Its `<#part>` tag, the
media type from the name's extension (`application/octet-stream` for one
not known), goes on a line of its own when the copy is made: with the
caret in the body, at the caret's line (before it when the caret starts
it, else after it, and past the `<#/part>` of a tag the caret is on or
whose close it starts; of a selection, its lower end's line), and with
the caret in the headers at the end of the draft, unsaved as any edit
is. The CLI's `attach_file` appends it to a retained draft's end, saving
the tag into it; an answer carrying a `warning` took the tag but could
not confirm the save durable, and keeps the copy. The send reads the
copy, so a file changed or removed after it was attached does not
change the message, and the copy retires
with the draft to `sent`; a copy whose tag is deleted from the draft, or
undone, stays in the sidecar while the draft is one and is removed when
it is sent, so the retired sidecar holds what went. A copy is also named
for the recipient without a bidirectional control a name may carry, so
it cannot show another extension than it has. A tag written by hand
still attaches the file it names, read when the draft is sent. Nothing
is attached while a send is awaited or once the server has taken the
draft.

## Sending

C-Return, or the Send label, sends the draft being edited: it is
saved first when it has unsaved changes, then handed to the account's
server through JMAP mail submission (RFC 8621 `EmailSubmission`), which
the server must list for the account (`urn:ietf:params:jmap:submission`
among its `accountCapabilities`; Stalwart, Cyrus, Fastmail and Apache
James do). td-mail reads the draft back as message-mode wrote it: the
headers to `--text follows this line--` (or, for a plain message pasted
in, to the first empty line), of which `From`, `To`, `Cc`, `Bcc`,
`Reply-To`, `Subject`, `In-Reply-To` and `References` are sent and any
other is refused by name; the text after it; and each MML
`<#part type="…" filename="/absolute/path" …>` tag as a regular file to
attach, uploaded as a blob (the `type` a media type, `kind/subtype`; an
attached message that is not ASCII goes as `application/octet-stream`, so
that everything td-mail sends is ASCII and any mail server relays it;
a line quoted `<#!`, as forwarded text is written so a message cannot
name a file to attach, is sent as text with one `!` fewer, as Emacs
sends it). `From` must be one address that one of the account's
identities sends as (the server's `Identity/get`, an exact identity
before a `*@domain` one), and `To`, `Cc` and `Bcc` must name a
recipient between them. The server assembles the message from these
parts (`Email/set` creates it in the Drafts mailbox, `$draft` and
`$seen`, in the same request as `EmailSubmission/set` sends it; on
success the server drops `$draft` and moves it to the Sent mailbox; an
account without a Sent mailbox keeps it in Drafts, one without Drafts
creates it in Sent). Roles take precedence; otherwise td-mail uses a unique
root folder named Drafts or Sent without a role, case-insensitively. If
neither exists, a fresh send creates Sent and confirms it by listing the
folders again and matching the returned ID to a reusable Sent destination
before creating the message. Ambiguous names with no usable destination
refuse the send; they do not cause another folder to be created.
Retries check submission history first, then the folder IDs recorded for
the original attempt. Renaming folders cannot redirect this check. A missing
recorded folder, or a legacy record without folder IDs and without a matching
submission, refuses automatic retry and names the record for manual recovery.
Folder refusal leaves the local draft intact. A submission the
server refuses, by a refusal or an error of its own, has the copy
`Email/set` made removed again; a message sent but left a draft by
the server, its filing refused, is reported so ("kept in Drafts, still
a draft: …") and is sent all the same. The Date and Message-ID are
td-mail's. Attachments are refused before any upload when one is not a
regular file or is larger than the server's `maxSizeUpload` or the
fetch service's 32 MiB request bound; each is read from the file
opened, to a byte past the ceiling at most.

A send whose answer never came (the fetch service or the server not
answering, an answer that could not be read, or a `serverPartialFail`)
may have gone: it is refused with that said, and the next send of the
same draft asks the server first, in this td-mail or after a restart, by
the Message-ID the attempt carried and when it was made. The identity's
submissions around then (`EmailSubmission/query` by identity and time, a
day of slack either side for the clocks; the match is by Message-ID, the
window only bounds what is read; then `EmailSubmission/get`) are read
with the messages they sent, and the one carrying the Message-ID is the
answer, its mailbox read back. With none on record, the copies made in
that window in the mailbox the send creates in and in Sent
(`Email/query` by mailbox and time) say: one carrying the Message-ID and
no longer a draft where it was made (filed to Sent by a server that
keeps no submissions) went, and is the answer, "none on record" as its
submission; one still a draft where it was made is removed, but only
while it is still a draft there, and the submissions are read once more:
if none sent it, the draft is sent afresh. A copy that was gone before
td-mail could remove it may have been sent first: with no submission on
record the send is refused, then and later, naming the record. When no
copy is there, the
server may still be at work on the attempt, so the draft is sent afresh
only two minutes after it, and until then refused with the seconds that
are left. When a message sent in that window was deleted since, it may
have been that one: the send is refused, naming the record, for the
person to decide.
Only those two mailboxes are read, so a copy delivered to this account
is never touched. (A query by the Message-ID header would name the copy
directly, but servers answer that filter as they please: Stalwart
matches nothing by it, so nothing here rests on it.) The attempt is
recorded beside the draft before the request goes
(`td-mail-draft-ID.eml.lost`, private: the Message-ID, when, the
identity, the folders the send creates in and files to, and, when the
clock was set back since, `waits-since`, from when the two minutes count
instead) and removed when the server refuses it or when the draft,
sent, is retired to `sent` (a draft outside a `drafts` directory, which
is never retired, has its record removed once the server answers that
it went), so an answer lost to td-mail ending
mid-request, or td-mail ending before the retire, or a retire that
fails, is asked about too; a record that cannot be kept refuses the send
before anything goes, and one that cannot be read refuses it, named,
until the person, having checked Sent, removes it. So nothing is sent
twice for want of an answer, except on a server that keeps no
submissions and left the copy a draft, or when two td-mails send the
same draft at the same moment, which nothing guards. What is settled is
the attempt: a draft edited after its answer was lost and sent again is
answered with that attempt when it went, the edits not sent.

While the answer is awaited the draft is held read-only, so the file
sent is the file retired: a second send, a save and a close, the
window's included, are refused in the status row until it comes. The
wait is bounded only by the fetch service's timeouts on each request
of the send (a minute for the head, five for the origin), since the
person asked to send and is waiting on it. A refusal (the server's,
the draft's, the connection's; offline there is no queue, the send is
refused at once) is the status row's and the draft is the pane's again
to be mended. Sent, the draft and its `td-mail-att-ID` sidecar are
moved together, or not at all, to `$XDG_STATE_HOME/td-mail/sent` (the
`sent` directory beside `drafts`, made private as it is) and the view
closes. Once both have moved, the retired draft names its attachments
where they now are: each tag whose `filename` is inside the sidecar,
however the path is spelled, is pointed into `sent` and the draft
replaced whole (a tag naming a file elsewhere, or climbing out of the
sidecar with `..`, is left as written); then a file in the sidecar no
tag names, which did not go, is removed, matched by what each tag
opens rather than by its spelling, and only when the draft reads back
as a send and every tag it names is found. Both are best effort and
logged, since the move has happened. The log records the message id,
the submission id, the mailbox the copy was kept in and the retired
path.
A sent draft whose name is already in `sent` is not overwritten: the
draft stays open, sent and still held, the status saying so; Send then
retries the move alone, never the send, and Close puts the draft away.
Nothing deletes a retired draft. The CLI's `send_draft` sends and
retires the same way.

A reply goes to the message's Reply-To, else to its sender. A reply to a
message one sent oneself goes to whom that message went, unless it names a
Reply-To or went to nobody else.

A reply or forward is written so it reads back as the message it came
from: a display name with a comma, quote or bracket is quoted in the
header, a control character in a decoded subject or name is a space on
its one header line, and everything the message supplies below the
separator (the forwarded header block, the "wrote:" line, the text)
has each line beginning `<#` quoted `<#!`.

Attachment-bearing drafts require a UTF-8 storage path without quotes,
backslashes, angle brackets or control characters; unrepresentable MML
paths or content types fail explicitly instead of pointing elsewhere.
Descriptions replace control/attribute characters for display. Colliding
sanitized attachment names refuse before writing files.
On preparation failure, only that attempt's created files and sidecar
directory are removed; cleanup failure reports the remaining paths. This
is best-effort error cleanup, not recovery from process death or power loss.
Older runtime drafts are not moved or deleted automatically.

## Requirements

- Rust toolchain (stable) with Cargo. No crates at all: td-mail is `std` alone,
  and `Cargo.lock` lists one package, td-mail itself.
- A JMAP server/account.
- td's fetch service, listening at `$XDG_RUNTIME_DIR/td-fetch/socket`. td-mail
  opens no socket of its own: every request goes through the service, which
  holds the TLS trust, the resolver and the timeouts. Inside a td jail the
  `sockets=fetch` grant provides it; elsewhere, the td-mail
  `./install-apps` installs serves one for its launch (below), or td-mail
  reports that it is missing and starts from its cache.
- A password source per account: td's credential portal for
  `secret = "portal"` (the secret stored as mail/NAME for `[account.NAME]`,
  read through the `/app/bin/td-secret` helper packaged beside td-mail, so
  inside a td jail only; submit it from the human session with `td-secret set mail/NAME < file`, then press Ctrl+Alt+Esc and W, verify the target and touch the enrolled token), or
  a non-interactive credential command for `password_command` (for example
  `pass`), or a file for `password_file`.

## Build

```bash
cargo build
```

Release build:

```bash
cargo build --release
```

## Install

From this repository:

```bash
cargo install --path .
```

Or use the compiled release binary directly:

```bash
./target/release/td-mail
```

## Updates and configuration on td

On an ordinary host, `./install-apps` builds and installs the native client
and its fetch-service launcher. Restart td-mail after updating. This does not
update any mail server.

On a td system, mail is a packaged application launched from the desktop.
It updates with the system deployment, not with a host `./install-apps`
installation. Use the normal `td-update` build/install and secure-attention
approval, then boot the new deployment; an explicitly enrolled administrator
can use the [trusted-main update interface](../td-update/ADMIN.md).
Updating the system preserves application data and configuration.

The packaged app reads the human user's `~/.config/td-mail`, mounted into its
jail, and keeps its cache, data and state under `.td/app/mail` in the home of
the account it runs as, which the human user cannot read
(`applications/updates.md`). It carries
no shell, so no `password_command` can run there: use `secret = "td-pass"`,
as the provisioned account `main` does, and the app's server/address setup
form, or a `password_file` kept in that directory (below), which needs no such
approval and which SSH access can read. Approving the account in td-pass requires
the physical authorization described below; SSH access to the human account does
not confer it.

For a direct connection to td-mta, set the account's HTTPS discovery URL and
username in the app, for example `https://mx.example.com/.well-known/jmap`
and `me@example.com`. Keep portal credentials in the packaged app.
No local td-mta or Unix socket is needed.
After connecting, verify that folders and one message load online. Keep an
existing local-socket account distinct from a direct-server account on hosts
that intentionally use both.

## Setup

Default config path:

- `$XDG_CONFIG_HOME/td-mail/config.toml`
- Fallback: `~/.config/td-mail/config.toml`

As the XDG base directory specification says, a relative or empty
`XDG_*` value is ignored, and `HOME` counts only when absolute; with
neither, td-mail names no default configuration, keeps no cache, log or
spam model, and never falls back to the working directory or a shared
`/tmp` directory.

Example config:

```toml
[ui]
page_size = 100
mouse = true
sync_interval_secs = 60

[mail]
archive_folder = "Archive"
deleted_folder = "Trash"
# Optional: override From used for draft generation
# reply_from = "Me <me@example.com>"

[account.personal]
well_known_url = "https://mx.example.com/.well-known/jmap"
username = "me@example.com"
secret = "portal"

[account.work]
well_known_url = "https://mx.work.com/.well-known/jmap"
username = "me@work.com"
password_command = "pass show email/work.com"
reply_from = "Me <me@work.com>"
archive_folder = "Old Mail"

[retention.work-archive]
folder = "Old Mail"
days = 730
account = "work"
```

An `[account.NAME]` section may set `[mail]`'s `reply_from`,
`archive_folder`, `deleted_folder`, `archive_mailbox_id` and
`deleted_mailbox_id` for that account alone; what it leaves unset is
`[mail]`'s, except that an account setting a folder or its mailbox id
takes no mailbox id for it from `[mail]`, since a mailbox id names a
mailbox on one server. The mailbox ids are read by `--cli` alone.

A `[retention.NAME]` policy with `account = "NAME"` is that account's
alone, and one without it applies to every account. A rule in
`rules.toml` takes `account = "NAME"` the same way. The legacy `[jmap]`
section's account is named `default`. A policy or rule naming an
account the configuration does not have is refused: the configuration
does not load, and the rules file is not used. So is an unknown key in
a rule, its actions or its triage, so a misspelled `account` cannot
leave a rule running for every account.

A td-mta on the same machine can serve a private Unix socket without
certificates (its `local_jmap` listener):

```toml
[account.local]
well_known_url = "http://localhost/.well-known/jmap"
unix_socket = "/home/me/.local/state/td-mta/jmap/socket"
username = "mail@example.com"
password_command = "cat /home/me/.config/td-mail/local.password"
```

Use the socket path the listener is configured with. It must be an absolute,
canonical path of at most 107 bytes, with no control characters. The socket
must belong to your user with mode 0600 in a mode-0700 directory. Parent
components must be physical directories owned by root or your user; a
writable ancestor must be sticky. Keep other users from writing these paths.
`unix_socket` requires the exact discovery URL above and cannot be combined
with `tls_ca_file`. Account authentication remains required.

After `./install-apps`, ordinary `td-mail` grants its fetch service only the
configured socket paths. No shell wrapper or renewal job is needed. All
session, API and download requests stay on that socket; a remote advertised
URL or redirect is refused, with no TCP fallback. Public content requests
cannot use it. The server may be stopped when launching; the grant is
checked on connection, so cached offline mail remains available. Restart
td-mail after changing `unix_socket`; edit these accounts in the config file
rather than the HTTPS setup form. Configuration files are limited to 1 MiB.

For a private HTTPS server, an account may set
`tls_ca_file = "/absolute/path/to/ca.pem"`. The file contains public CA
certificates in PEM format (1–65536 bytes), never a private key. td-mail
reads it when connecting the account; reconnect after replacing it.
For HTTPS requests to the origin of that account's `well_known_url`
(scheme, hostname and port), these certificates replace the public roots.
Certificate signatures, expiration and hostname checks remain enabled.
Other origins, including redirect destinations and separately hosted JMAP
API or attachment endpoints, use the normal public roots. Configure the
final discovery URL directly if a private server redirects to another
origin. A message's pictures, its HTML's and its attachments', are
never fetched from another origin, whatever the setting (see HTML mail
and Attachment pictures). Accounts without this
setting are unchanged. An unreadable or invalid bundle fails the
connection; there is no fallback to public roots for the configured
origin and no certificate-verification bypass.

The file must be readable by td-mail itself; inside a jail, use a path
visible in that application's configuration directory. The fetch service
receives bounded certificate bytes, not a host pathname. This option does
not change its destination policy: the td image service still refuses
loopback. The host launcher installed by `./install-apps` permits local
mail-server requests while keeping public-content fetches off loopback.

The interactive client watches mailbox and email changes over a streamed
GET to the configured HTTPS origin using td-fetch’s public roots. The
stream sends the account’s Basic credential and follows no redirects.
Accounts using a private CA or a Unix socket use timed and manual refresh
through the broker’s counted requests. Up to two accounts can watch at once.
Windows with more than sixteen accounts use timed refresh for all accounts.
The CLI and offline windows never open event streams. Each successful stream connection
requests current mailbox counts, including after a disconnect. Stream
failures retry after two seconds, backing off to one minute. The broker
bounds each response to 512 KiB and td-mail bounds each event to 8 KiB.

Each account sets exactly one of `secret = "td-pass"`, `secret = "portal"`, `password_file`, or `password_command`.

`password_command` runs through `sh -c`, so it works only where td-mail has
a shell: td's `mail` application carries none, and there the window says so
and points at td-pass rather than at the server or address.

`password_file` names a file holding the password, which td-mail reads
itself, so it needs no shell. A relative name is relative to the directory of
`config.toml` and may not climb out of it, and `~` is not expanded:

```toml
[account.work]
well_known_url = "https://mail.example.com/.well-known/jmap"
username = "me@example.com"
password_file = "work.password"
```

The file must be a regular file only its owner can reach (`chmod 600`), at
most 64 KiB; trailing newlines are trimmed. td's jail mounts
`~/.config/td-mail` at another path and holds little else of your home, so keep
it there and name it relatively: an absolute path under your home does not exist
in the jail.

The password rests unencrypted. Your account's unjailed processes and SSH
sessions can read it, even while td-pass is locked, and nothing binds it to a
server: changing `well_known_url` or using the setup form sends it to the new
server at once, where td-pass would ask for a new approval. td-pass is the
source that guards these.

On td, the protected source is `secret = "td-pass"`. Try connecting the
account, then open td-pass from the launcher (PASSWORD NOTEBOOK). Unlock
it, select a saved entry with a password/token, choose Mail, and approve
the exact account, server URL and username shown. Retry mail. The
binding is remembered, but the notebook must be unlocked for release.
Changing the URL or username needs a new approval. This source preserves
the password exactly, including trailing newlines. Clearing the entry’s
password revokes its bindings. Legacy fallback is supported via `[jmap]`
with `well_known_url`, `username`, and one of those; its portal
credential is mail/default.

The window opens before any account is connected, so the credential and
discovery round trips never hold it; the mailbox list loads once the
connection is decided. Every account is opened at start and stays open,
each with its own backend: one connection is made at a time, the shown
account's first. With two or more accounts the window keeps an account
tree at its left: "All inboxes" first, with every inbox's unread count,
then each account's heading, with its inbox's unread count (`...` until
its folders are listed, `offline` when the fetch failed), and its
folders under it. "All inboxes" opens the unified inbox: every
account's inbox in one list, newest first, each row naming its account.
Return reads a message on its own account (it is marked read there, a
reply or a draft from it is that account's, and `n`/`p` there step
through that account's messages); `a` and `d` move it to its own
account's archive or trash, `u` and `f` toggle read and flagged, each put
back if that account refuses; `g` asks every account again, and
returning from a message asks its account. A draft composed from the
unified inbox itself is from the account last shown, which the status
row names. Each account's inbox is fetched a page at a time, and the
list stops where an account with older mail still unfetched stops (the
count reads `n/m+`), so nothing older of another account is missing
above the last row; moving to the last row fetches that account's next
page. Tab moves the keys to the tree and back
(Escape or `q` give them back too, and any other key gives them back
and acts in the view); `n`/`p`, the arrows, the page keys, Home and End
move in it, and Return, Space or a press opens an entry in place of the
views: a heading opens the account's own page (its folder list, where it
is set up and reconnected), a folder opens that folder's mail over it,
so `q` returns to the account's page. The account already shown keeps
its page and what it cached; another's page starts from the folders the
tree holds. Opening is refused while a draft is open, and the tree never
has the keys while one is edited. The tree draws its cursor only while
it has the keys, and taking them scrolls it into view. `u` in the tree
marks every message in the selected folder read, as `u` (Mark read) on
an account's page does; the folder's list and the unified inbox show
them read when the account answers. The wheel scrolls whichever side
the pointer is over, the tree's rows without moving its selection,
whichever side has the keys; a press on the tree's scrollbar track
pages it and its thumb drags. The tree's right edge (its last few
pixels, beside the scrollbar) drags to resize it, and `<` and `>` in
the tree narrow and widen it, from 12 cells to half the window; a name
too long for the tree is cut short with `…` a cell before its unread
count. A window narrower than three default trees (72 cells) shows the
tree over the views only while it has the keys, and has no width to
change. Switching accounts connects nothing again. With automatic sync
enabled, a JMAP state-change notification refreshes the affected account's
folder counts even while you compose. When the account tree is hidden,
the draft's status row shows the inbox unread count. A push refresh
keeps the selected message visible when a server limits the first page. While
you browse later pages, folder counts stay current and the list keeps its
loaded pages until you refresh it or reopen the folder. The folder counts
also refresh at `sync_interval_secs` while you read, scroll or type, so they
stay current when push is unavailable. Message-list polling waits for idle.
Setting the interval to zero disables automatic sync. Reading, marking unread
or moving a message still refreshes the affected account's counts. A locally
queued write shows its cached counts. The next successful live folder listing
supplies and saves the server's counts. If an account cannot be reached
(server down, network not up yet, placeholder credentials), td-mail lists
what its cache holds instead of exiting, and everything it cannot serve
from the cache says why the connection failed
(`... (offline mode: <reason>)`), as the log does; `R` in the mailbox list
asks for the shown account's connection again, ahead of any account still
waiting its turn; an account already connected goes on serving with its
connection meanwhile and refreshes its folders once the new one is made.
Every account's backend scores and trains the one spam model, so
training in one account is not lost to another's save. Each account
costs the window a backend thread. Up to two accounts can watch for changes
at the same time; other accounts use idle refresh. A configuration with
more than 16 accounts uses idle refresh for every account, leaving capacity
for account backends and the bounded fetch-socket connector. The packaged
jail caps td-mail's tasks at 32.

Optional rules file path defaults to `rules.toml` next to your config; override with `--rules=PATH`.

## Pattern dialect

`mail.rules_mailbox_regex`, `mail.my_email_regex` and every `regex` in
`rules.toml` are **POSIX Extended Regular Expressions over bytes**, with GNU's
`\w \W \b \B` and an optional **leading** `(?i)` for case folding.

Also accepted: `\d \D \s \S` as the ASCII classes, `(?:…)` as a plain group,
`[[:word:]]` and `[[:ascii:]]`, and `\. \[ \] \( \) \| \+ \? \* \{ \} \^ \$
\\ \/ \-` as the literal character (`\t \n \r` as the byte).

Refused, each naming its byte offset in the pattern: `\uXXXX`, `\x…`,
`\p{…}`/`\P{…}` and any other unknown escape; a backreference; lookaround
(`(?=` `(?!` `(?<=` `(?<!`); a named group; a comment group; an inline flag
group that is not the leading `(?i)`; a non-greedy quantifier (`*?` `+?` `??`
`{n,m}?`); `&&` inside a bracket expression; a negated shorthand inside one
(`[\S]`); a non-ASCII character inside one; an unbalanced paren or bracket;
and a pattern over 4 KiB. A refused pattern is a configuration or rules
error naming the pattern and the reason.

Matching is POSIX **leftmost-longest**, so `x|xy` matches `xy`. `.` is one
byte and matches a newline. `(?i)`, `\w`, `\b` and the named classes are
ASCII: `(?i)é` does not match `É`. A pattern too expensive to decide counts
as no match, so a rule that cannot be evaluated does not fire.

## Run

On a host, install it with the repository root's `./install-apps`, which
builds it with the other desktop programs and puts `td-mail` in
`~/.local/bin` as a link to td-net's launcher. Run that way, it serves
td's fetch service for this launch alone, runs td-mail under your
Wayland session and stops the service when td-mail exits
(`applications/host-mode.md#an-unjailed-installed-launch`). It is not
the jail: td-mail runs as you, with your whole privilege, and nothing
confines it. Building it needs Cargo and a C compiler (`cc`, `gcc`, or
`TD_CC_HOME`). All Cargo dependencies, including td-net's, are local.

```bash
./install-apps
td-mail
```

Directly, with the fetch service yours to serve
(`net/target/release/td-net fetchd run --socket "$XDG_RUNTIME_DIR/td-fetch/socket"`
after `cargo build --release --manifest-path net/Cargo.toml`), and
`CC=gcc` on a host without `cc` on `PATH`, as the linker:

```bash
cargo run
```

In the window, F1, or `?` in a view, shows the window's key list over
the frame: the shown view's keys first, then every other view's and the
window's own; F1, Escape or a click closes it. The Help label on the
bars of the mailbox and email lists, a message, a thread, the drafts, a
sent draft and a draft being edited shows it too; in a draft, where `?`
types, the label opens the list without typing. Only a press of the
window's own pointer does: td-mail has no control socket. Its rows are
`src/keybindings.rs`'s tables, spelled as td-ui's keymap spells chords
(`C-S-a`, `PageDown`, `1..9`), which the CLI's `keybindings` command
exports too, so the two cannot drift apart.

For all command-line options, run:

```bash
td-mail --help
```

## Unreadable messages

A `serverFail/messageInterpretation` response from td-mta triggers bounded
single-message isolation. The unreadable message retains its stored identity,
filing and date. Its subject and body remain absent; the window shows an
unreadable notice and CLI JSON sets `unreadable: true`. Rules, spam annotation
and automatic triage exclude it, whether they start by themselves or on
request, and a later online open or run retries its content.
Authentication, transport and other storage errors remain errors. A page that
is refused for its work, `serverFail/storageWorkLimit`, or for its time,
`serverUnavailable/executionDeadline`, splits its ID batch
in half, preserving the requested fields and order. Splitting stops at one
message: a singleton refusal is still an error, never an unreadable placeholder.
Summary and stored-metadata reads use the advertised `maxObjectsInGet`,
capped at 256 IDs; absent limits use 50. Body-bearing reads retain a
50-ID ceiling and also respect a smaller advertised limit. Work-limit
recovery performs at most `2 * batch_size - 1` read requests (511 for
a 256-ID summary batch), including the original, and logs every split. Interpretation refusal during
recovery still uses the separate single-message isolation below. Only
read projections use this recovery; mutations are never replayed by it.

CLI JSON also exposes the original `blob_id`. Pass that value to
`download_attachment` with a unique `name` ending in `.eml` and
`content_type: "message/rfc822"` to save the exact original bytes. An existing filename is refused.

Each refresh currently repeats isolation: one unreadable message in a full
50-message batch costs 52 requests. This bounded linear recovery is the
initial read milestone, with no negative-result cache or bisection yet.
Body-bearing message reads use batches of at most 50 IDs. Recovery adds at most one full
and one stored-only request per ID after the failed batch; additional header
properties are omitted from stored-only recovery. Thread reading uses
`Thread/get` membership followed by those batches, without a 500-message cut. Raw spam-training fetches still require UTF-8;
that pre-existing limitation is separate from byte-exact original export.

## Read-only server accounts

A connected account advertised as JMAP `isReadOnly` refuses mutation batches,
uploads and sending before transport. Automatic filing rules do not run, new
online mutations are not queued or projected into the cache, and previously
queued operations remain retained without replay. Reading, search, raw messages
and attachment downloads remain available. These client guards complement the
server's authorization checks; they do not grant authority.

The window title identifies a selected read-only account; the unified inbox
names its read-only accounts. Opening or navigating to unread messages leaves
them unread. Explicit write commands still report the read-only refusal.
The cache retains the last discovered account policy across offline restarts
and refuses offline queueing for a known read-only account. Discovery updates
that policy when reconnecting. A cache write failure is logged; a missing or
recreated cache has no retained policy. The server remains authoritative.
Use a separate configured account name/cache for each server of one mailbox.

## Comparing two accounts

`td-mail --compare OLD NEW` says whether all mail of the configured account
OLD is in the account NEW, and the same: after mail was moved to another
server, for one. It asks both servers as td-mail always does, changes nothing
at either, opens no window and needs no display.

```text
td-net launch /path/to/td-mail --compare old new --read-all --config=/path/to/config.toml
```

It compares each message's received time, size, folders and flags, and with
`--read-all` also every byte, by the SHA-256 of the message as each server
gives it out. Two messages are taken for the same one by their time and size,
so without `--read-all` nothing is said of what is in them. Times are compared
to the millisecond, as td-mta keeps no more of them: `.123456` of a second at
one server and `.123` at the other is the same.

The first lines show each folder with the number of its messages at both
servers and a digest of all that is compared of them. The digests are the same
only if all of that is. A line says `not all read` if a server did not give
some message of the folder. A folder at NEW is taken for the one at OLD that has
its role, else its name in the same place, also with a number behind it, else
for the one whose messages lie in it; if the names differ, the line has both.

Then each message that is not the same has a line:

| Line | Meaning | Explained |
| --- | --- | --- |
| `missing` | it is at OLD and not at NEW | no |
| `other bytes` | not the same bytes, with the same time and size | no |
| `other folders or flags` | both are given | no |
| `deleted` | it is at NEW only, in the Trash and nowhere else: a copy puts there what was deleted at OLD | yes |
| `only here` | it is at NEW only, elsewhere | with `--switched` |
| `changed` | other folders or flags | with `--switched` |

`--switched` says that NEW is in use already. From then on mail arrives there
and is moved and read there, and what changes at OLD is not taken over. The
command cannot tell such a change from a fault. So compare once without it at
the time of the switch, when nobody uses either account, and see that nothing
is unexplained. A message that is `missing` is never explained, also if
somebody deleted it at NEW for good.

The last line says whether anything is unexplained, and so does the exit
status: 0 if nothing is, 2 if something is, and 1 if the comparison did not
come to its end. A message that a server does not give to read, one in a folder
that its server does not list, a folder that has none at NEW, and a list that
is not as long as the server says all count as unexplained.

What it says holds for the mail that was there all the while that the servers
were asked for their lists. Mail that comes or goes meanwhile moves the others,
but hides none of them: each part of a list begins before the end of the one
before, by a quarter of what the server gave last, and has to hold a message of
it. If more than that went between the two, if the list more than doubled, or if
it is not as long as the server says, it is read once more from its start. After
three times the command ends, or reports how many messages are not listed. A
message that comes meanwhile is for the next comparison.

With `--read-all` every message is loaded from both servers, one at a time
from each. That is twice the size of the account, and one request for each
message: for 10 GB over a home line better run it on a td machine near the
servers, such as a cloud devbox. There, build td-mail and `net` as above, and
write a configuration of its own with both accounts. On a machine without `sh`
the passwords come from a `password_file` each, which is deleted afterwards.

If a server or the line is away, the command asks again for nine minutes and
then ends, saying how many messages are read. A message whose reading makes the
server go away four times over is given up, and the next one is read. The same command goes on there:
the digest of each message that was read is kept under
`$XDG_STATE_HOME/td-mail/compare` until a comparison has read all.

## Memory

td's jail lets td-mail grow to 352 MiB before it throttles it
(`memory-high`) and to 416 MiB before it ends it
(`recipes/src/recipes/mail.rs`), room for the mailbox and the message
beside a rendering's and a page's terms.
td-mail renders a message's HTML as text, for the message view and for a
reply's quotation, on the window's thread, one rendering at a time, within
`compose::HTML_LIMITS`: the first 512 KiB of the HTML, and an 8 MiB
output budget (td-html/DESIGN.md, "Resident rendering cost"). A body past
512 KiB ends with td-html's notice that the rest is not shown; ordinary
HTML of 512 KiB needs under 6 MiB of the budget, so the budget cuts only
hostile markup, such as one-letter paragraphs nested in quotes. A
plain-text body is shown and quoted to the same 512 KiB, then the same
notice, so a body of many short lines, a string each in the view, costs
no more. The CLI's `body` is the same text, cut the same way, and a cut
one sets `body_truncated`, as `max_body_chars` does.

Desktop search checks cached headers and previews first. Account workers
share one additional small HTML rendering at a time, limited to 8 KiB
of input and 32 KiB of output. A match past that cutoff can be missed.

Measured on a development host, release build: td-mail started offline
under a headless td-compositor with the pinned monospace face holds
21 MB resident at 1920x1200 and 32 MB at 2880x1800, beside its window's
shared-memory buffers, 9 or 20 MB each, of which td-ui keeps up to three:
47 to 92 MB in all, and the prose faces a page is drawn in, read at
startup, 4.9 MB more: 52 to 97 MB. The costliest hostile shape measured
through the view's rendering, with its text, lines and links kept, and
then a
reply's quotation of the same HTML, is one-letter paragraphs left open
inside 62 quotes inside a link with a 16 KiB target, each line's quote
marks then carrying the target: it peaks 74 MB above the test's 2 MiB
input. The window's prose faces hold, besides their bytes, an atlas page
with its keys and shelves for each of three faces at the raster's size
and td-ui's `prose::ATLAS` for every other size a page draws, 21.5 MB
at most, so 148 to 193 MB in all, under 352 MiB (369 MB) at either
size, which leaves the rest, after a page's terms below, for the mailbox
and the message itself. A test holds
`HTML_LIMITS` to td-html's rule (100 bytes a byte of input, 1.25 a byte
of budget) beside the larger baseline, the faces' glyphs and the view's
kept text; those figures and the jail's are copied by hand, and reviewed
when `mail.rs` or the limits change.

A message's pages are made, laid out again and its pictures decoded on
a thread of their own, td-mail's page thread (`ui::worker`), one job at
a time. The window creates the page budget when it queues a fresh page.
The job's plain strings and attachment-name list spend reservation
attempts on that root. Layout, band markup and the font measurement
cache also charge their storage to its 32 MiB byte ceiling. Each queue
slot charges the worker's own 1 MiB pool. Starting the worker spends
a pool attempt to copy its thread name. The frame that
asks waits up to 40 ms, so an ordinary message shows at once, and past
that shows the status row's `Laying out the HTML` until the page comes,
the poll quickening to 20 ms meanwhile. A job let go first, as before a
text renders or for another message, gives up its copy of the HTML at
once, is cancelled between td-page's steps, and its answer is dropped
there, never shown. The allocator gives that thread an arena
of its own, which keeps its peak beside the window's: so the same test
holds a rendering and a page's budget together to the jail, with what a
page's layout holds beyond its budget, td-layout's uncharged working
memory, which the rule does not model but holds at 25 MB, within the 29
MB by which a rendering's term exceeds the budget, and which is held by
measurement: release build, at 2880x1800 in the prose faces, each
hostile shape at the input limit and each cut to the most of it whose
page fits the budget, opened in the view, laid out as its page, then
quoted for a reply, one shape a process, the page made on the page
thread (`ui::page` test `measure_pages`). Making a page added at most
23 MB of resident memory to the view's, for nested tables, and at most
17 MB beyond the budget it used, for styled divs whose page steps down
to its text; the costliest page laid whole came to 36 MB in all. The
costliest whole is the open paragraphs in quotes above, whose page
falls to its text, at about 83 MB in all, the reply's rendering no
longer reusing heap the page let go, within the rule's 138 MB for the
kept text, a rendering, a page and its layout. A 100 KiB newsletter of
nested tables and inline styles uses 1.5 MiB of the budget and is laid
out in 21 ms. The ladder's steps take
up to 2 s on this host for hostile shapes (a table, empty paragraphs),
and the jail's CPU share of half a core may double that, on the page
thread, the window meanwhile showing the status row's note. A message's
pictures are held beside its page. The view supplies the decoded and
fitted budgets for each message. The decoded budget also admits the
selection and fetch metadata, the worker's decode and the snapshot
returned to the page. The byte terms are 24 MiB for those decoded, each
decoding's peak charged there before it begins, 16 MiB for the copies
fitted to their boxes, and a body of at most 8 MiB (an attachment's;
a `cid:` part's is 2 MiB), the one fetch asked at a
time, moved to the page thread to decode, not copied; a job let go may
still be decoding its body when the next message's comes, so the same
rule counts two (`compose` test `the_html_limits_fit_the_jail`): it
then leaves 53.6 MB under the jail for what the terms leave out, of
which it holds 20 MB. The attachments' own page is
made within the page's 32 MiB budget beside the message's.
An SVG part's drawing, the painter's scratch and its pixels are all
charged to the 24 MiB, so it adds nothing to the rule; so are an
inline drawing's markup, written out of the page's tree, and its
painting. A message's SVG parts and inline drawings cost the page
thread their reading and their painting. Reading
is not charged to the paint work: a message's is held to 16 Mi of
td-svg's work, td-html's parse steps among it (`ui::pictures`
`MESSAGE_SVG_WORK`), and to the 4 MiB of bodies it reads
(`MESSAGE_SVG_READ`); painting to the 192 Mi of td-page's. These are
work and bytes, not time: a unit of td-svg's work is meant to cost
about a step of td-html's tokenizer, about 5 to 10 ns on this host,
and the bytes hold the shapes whose units cost more. The costliest shapes
measured on this host (release build, `ui::pictures` tests
`measure_svg_reading` and `measure_message_paint`, the least of five
runs on a host loaded 13 to 22 on 16 cores): for the work, styled
rects and sheets of pseudo-classes, 0.11 to 0.13 s for the 16 Mi (7.7
ns a unit at most), children stepped over 57 ms, and `<b>` tags of
255 attributes cloned by td-html 97 ms; for the bytes, four 1 MiB
parts of unknown character references, 0.30 s, spending 14.8 Mi of
the work, and of runs of `<` 0.27 s, spending 8 Mi; painting the
192 Mi, 0.29 to 0.39 s (fills, strokes and gradients). Sixteen
256 KiB diagrams spend 15.3 Mi, and SVG files about 3.6 units a byte
(4.6 at the 95th percentile), so a message of 4 MiB of such parts may
meet the work before its bytes; a 256 KiB diagram and a few logos are
all shown.
Each that an `img` of the shown page names, and its inline drawings
painted, all at once, lay it out again on the page thread, the old
layout kept beside the new within the page's budget and shown until
it comes; refused there, the pages are made again whole for it and
any after, the old let go first, and put back where they were read.

A message is fetched whole, its body values included, to the fetch
service's 64 MiB ceiling; these limits bound what rendering it costs,
not what fetching it does.

## Development

```bash
cargo test
cargo clippy
cargo fmt -- --check
```

The window's native cases, `tests/control_process.rs`, launch td-mail
under the real headless td-compositor with its home, state and
configuration in a private directory. One, offline, composes with `c`,
attaches with C-S-a, a filter and Return in the finder, saves
with C-s, and reads the draft, its tag and the sidecar's copy back
from disk; td-mail has no control socket, so the files are the oracle.
The other connects to the CLI tests' mock JMAP server through a mock
fetch service, opens the inbox and its newest message with Return, and
reads the window back from the compositor's capture: the message's
attached PNG must cover its own size in its colour, so a picture laid
but not drawn fails it. Set `TD_MAIL_TEST_SHOTS` to a directory to keep
what it captured as PNGs. They are `#[ignore]`d for plain
`cargo test`; `ready` runs them, and so does:

```bash
target/release/td-builder gate-crates native-compositor --manifest-path td-mail/Cargo.toml
```

Read requests retry HTTP 429 or 503 at most four times when Retry-After is a
decimal delay of one through five seconds. Each pause is at least the supplied
delay and backs off through one, two, four and five seconds, allowing a busy
mailbox read to finish. A 503 without Retry-After uses the same backoff.
The pauses total at most twenty seconds, in addition to the bounded HTTP
attempts. This covers authenticated read bursts and the handoff between API
reads and downloads.
GET discovery/downloads and explicit Mail read batches use this bound; mutation
batches, transport failures and other statuses remain errors, as do 429 without
a supported delay, 503 with an unsupported supplied delay, and continued pressure. Delays are synchronous; ordinary mailbox
reads wait on the backend thread.

Read/unread, star and mailbox move updates require success or `notFound` for
every requested message before the client retires the queued change. Per-
message refusals or missing outcomes keep it queued for reconnect replay.
Earlier remote successes remain applied; retrying these flag or destination
assignments is idempotent. The existing optimistic local display and offline
queue remain in effect. Mailbox-wide mark-read freezes message IDs before
queueing (the cached IDs when offline, which may cover only part of the
mailbox). An online ID-query failure returns an error before queueing, so the
user can retry that action. Batch progress removes confirmed IDs durably; a
per-message refusal does not prevent later batches from running. An explicit
`notFound` resolves a flag or move assignment because the message is gone. New
flag assignments atomically supersede older queued assignments to the same
flag and message. A new move atomically supersedes older queued destinations
for the same message, including pending rule actions. Older thread moves and
unplanned rule runs must resolve on reconnect before a new move can be queued. Other refusals, including a missing
move destination, remain queued under the existing stop-on-failure replay
policy. They are logged and can hold later queued work;
this flow does not silently discard user intent. Folder deletion and recovery
from a permanently removed destination require a separate queue-policy
increment.
Legacy mailbox-wide entries freeze their selections before any reconnect
replay effects; new seen assignments are rejected while such an entry still
has no selection. Before replay effects, rules persist their concrete action list in the older
parent queue entry. A separate durable cursor retires completed actions without rewriting the
plan after every action, so a move cannot
hide a later failed flag action and replay cannot supersede newer queued user
choices. New flag choices also prune matching pending rule actions.
Bulk mark-read uses the discovered `maxObjectsInSet`, capped at 256 messages
per request (also the default when absent). Zero, negative, and non-integer
limits refuse discovery. Other mutation flows keep their existing batching
and result policy.

Mailbox creation requires a matching Mailbox/set account and call ID, an
explicit created.newMailbox.id, and no refusal for that creation key before
it reports success. A new folder is made at the top level, from where it can be
moved; Archive and Trash can be created through the client and selected by
their configured names. A duplicate name is reported as a refusal. Creation
is an online operation, not a durable queued assignment.

On the folder list `r` renames the selected folder, from the name that it has,
and `m` moves it: the cursor then picks the folder that it goes into and
Return moves it there, `t` moves it to the top level, and Escape leaves it. The
Folder menu has both, and `--cli` has `rename_mailbox` and `move_mailbox`. A
folder inside others is shown behind their names, as `Work/Deep`, which is also
how a rule or a setting may name it. A rule, a retention policy,
`archive_folder` and `deleted_folder` find a folder by its name, or by its role
as `trash` or `archive`; td-mail does not edit them, but says which of these
names no longer find the folder that they found before, the changed one or one
inside it. Both changes confirm the matching Mailbox/set call, account and
updated ID, are made one folder at a time and, like creation, only online. The
server refuses to put a folder into itself or into one inside it, and a second
folder of one name in one place.

Permanent deletion confirms the matching Email/set call, account and each
requested destroyed ID (or explicit per-object notFound). A method error,
missing result or different account leaves durable intent queued; replay no
longer interprets words such as "unknown" as proof of deletion. Requests obey
the server's maxObjectsInSet. td-mta accepts pure destruction requests and
atomically removes relationships and unowned bodies; shared or leased bodies
remain until their last owner releases them.

For a local td-mta account, run `./install-apps` and then ordinary `td-mail`.
The installed launcher permits loopback for mail-server requests, including
local discovery and attachment downloads. Public-content requests retain
loopback refusal. Your account's `tls_ca_file` still scopes certificate trust;
no shell function or special launch command is needed. This host-only policy
does not change the td image's confined fetch service.

For an explicit diagnostic launch with the broader loopback exception:

```text
~/.local/lib/td/td-net launch --allow-loopback ~/.local/lib/td/td-mail --config=/absolute/path/to/mail.toml
```

Add `--cli` for the JSON-line interface. The launcher preserves the Wayland
connection and stops its fetch service when td-mail exits. The option permits
loopback for this application's requests; certificate verification
and the account's `tls_ca_file` origin scope still apply. Prefer the ordinary
`~/.local/bin/td-mail` launcher, which keeps public-content loopback refusal.

### Uncached mailbox loading

Mailbox lists outside the configured automatic-rule folder scope fetch headers
and stored metadata first,
without downloading previews, MIME part lists or full message bodies. After
the interactive listing is delivered, the backend downloads missing bodies
for offline reading, one message between checks for queued commands. Opening
a message fetches its body on demand. Loaded bodies remain cached when
later summary refreshes update flags and folder membership. Offline lists can
show cached summaries, but opening a summary whose body was never downloaded
reports that the message is not cached instead of displaying an empty body.
Background caching is best effort: it keeps at most 1024 pending IDs per
account, dropping the oldest pending IDs when full, and stops on a fetch or
cache-write failure until another listing schedules work. Closing the client
discards pending work. A command arriving during a body request waits for that
request and its existing retry/deadline policy; background reads do not mark
messages read, run rules, or replace local flags and folder membership.
Automatic rules retain full-message input in matching folders, even for
`headers_only` queries. Thread and keyword lookups use at most 256 IDs per call.
CLI queries retain full bodies unless
`headers_only` is requested.

An empty, unfiltered interactive folder view shows its first summary batch
(up to 50 messages) while later batches and thread counts are still loading.
This preview does not advance pagination or mark the folder refreshed; the
final response replaces it. Existing rows and filtered views keep their
normal refresh behavior. CLI commands still receive one complete response.
The diagnostic log records first-summary count and elapsed milliseconds.


### Diagnostic logs

`$XDG_STATE_HOME/td-mail/td-mail.log` (normally
`~/.local/state/td-mail/td-mail.log`) records JMAP method names, HTTP attempt
latency, status, request/response byte counts, total transport latency and
retry waits. Status zero means a transport error. Timings include fetch-service
work and network/server time; they do not identify server stages by themselves.
Routine transport timing entries omit API payloads and credentials. Other
messages can include account/server names, message IDs, paths, browser URLs
and provider or password-command error text; the log is not a complete
redaction boundary. The file is created with mode 0600, and opening an older
log corrects its permissions to 0600.

Writers serialize with a process-shared file lock, including warnings and
errors; contention waits instead of silently skipping an entry. Disk/lock
failures report entries to stderr, including entries after failed startup
initialization. Each message is capped at 16 KiB before its timestamp and
level are added.
At 16 MiB, in-place compaction retains up to the most recent 8 MiB of complete
lines and adds a marker. This also bounds an oversized old log on its next
write. Compaction keeps the inode shared by running writers; it is not an
audit archive or crash-durable storage. Copy logs before reproducing a problem
if older history needs preservation.

Automatic filing keeps a message in its server-observed folder until its move
is confirmed. A refused online rule action remains durably queued without an
optimistic folder change, and the folder view reports that filing is pending.
Successfully queued rule plans count as processed even when their messages
remain visible, preventing repeated spam downloads and replacement plans.
While any durable write remains queued, automatic filing pauses until reconnect
replay resolves it; new messages remain eligible afterward. User-initiated
mutations retain their existing optimistic display and durable queue policy.
Interactive folder refreshes use summary reads when no unprocessed rule input
remains. A first classification pass still fetches full rule input and may
occupy the account worker; this does not introduce background rule execution.
