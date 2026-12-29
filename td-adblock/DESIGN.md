# td-adblock

td-adblock reads filter lists in Adblock Plus syntax and answers whether
a request is blocked. It is a `no_std` library (`td-std/DESIGN.md`) with
no `unsafe`, depending on td-alloc alone: the caller hands it the lists'
text, which it borrows, and a budget, which holds its index. It reads
network rules; element-hiding rules are counted and left to the caller.
td-web blocks requests by it (td-web/DESIGN.md, "Blocking").

## Syntax

A list is lines, each with white space at either end removed. A line
that is empty, begins with `!` (a comment) or `[` (the header,
`[Adblock Plus 2.0]`) is a comment. A line whose part before its first
`#` holds none of `/*|@"!` and whose `#` begins one of `##`, `#@#`,
`#?#`, `#@?#`, `#$#`, `#@$#`, `#%#` or `#@%#` is an element-hiding rule,
Adblock Plus's or uBlock Origin's, counted and not read. Any other line
is a network rule, read only when it is printable ASCII and at most
`MAX_LINE` (4096) bytes; one that is not is unsupported.

A network rule is an optional `@@`, making it an exception, a pattern,
and options after the first `$` from which the rest reads as an option
list (comma-separated items, each an optional `~`, a name of letters,
digits, `-` and `_`, and an optional `=` and value), as Adblock Plus's
expression finds them; otherwise every `$` is the pattern's. A pattern
beginning and ending with `/` is a regular expression, counted and
skipped. Otherwise:

- `||` at its start anchors it at the start of the URL's host or of a
  label in it, `|` at its start at the URL's start, `|` at its end at
  the URL's end, except after a final `^`, where Adblock Plus drops it:
  `||x.com^|` is `||x.com^`. A `*` at either end is dropped and undoes
  that end's anchor.
- `*` matches any run of bytes; `^` matches one byte that is not a
  letter, a digit, `_`, `-`, `.` or `%`, or the URL's end; every other
  byte matches itself, ASCII case ignored unless `$match-case`.

The options read:

- Types: `document`, `subdocument`, `stylesheet`, `image`, `script`,
  `xmlhttprequest`, `websocket`, `font`, `media` and `other`, each
  negated with `~`. Check a WebSocket against the socket URL itself
  (`wss:`), with the initiating document's URL as its page.
  With none named, a rule applies to every type but `document`, as
  Adblock Plus has it: a navigation is blocked only by a rule naming
  `$document`. Named, it applies to those named less those negated;
  negated alone, to the default less those. `object`,
  `object-subrequest`, `ping`, `popup` and `webrtc` are
  requests td makes none of: named, they add nothing, so a rule naming
  only them is inapplicable and skipped; negated, they change nothing.
- `third-party` and `~third-party` (below, "Party").
- `domain=`, entries separated by `|`, `~` before one excluded, each a
  host name of letters, digits, `-` and `.`: the rule applies on a page
  whose host is the most specific entry it is within, or within none
  when no entry includes. An entry with a `*` (uBlock Origin's
  `example.*`) or any other byte makes the rule unsupported.
- `match-case`.

Any other option (`redirect=`, `important`, `csp=`, `generichide`,
`elemhide`, `badfilter`, `rewrite=`, a negated `domain` or `match-case`,
an option in another case) makes the rule unsupported. An unsupported
rule is skipped whole, never applied with the part read: a rule is
applied as its list means it or not at all. Skipping an exception
leaves the blocking rules it would have answered in force, so there td
errs toward blocking more than its list means: an `@@` rule whose
`domain=` names a wildcard (`example.*`) or an IPv6 address, one naming
`genericblock`, and one joining an option td does not read to a type,
as `@@||google.com/recaptcha/$csp,subdocument` does, each leave blocked
a request the list itself lets go. A `badfilter` rule withdraws the
rule it repeats; EasyPrivacy's one withdraws an exception, so skipping
it errs the other way, keeping an exception the list withdrew.

## Party

A request is third-party when its host and its page's are of different
parties. Compare hosts case-insensitively without the final DNS root
dot. An IP address is its own party. For DNS names use the last two
labels, except under `co.uk` and `github.io` where the next label
identifies the tenant. So `static.a.github.io` and `a.github.io` are
one party and `b.github.io` is another. A suffix alone is separate
from any tenant.

This is an approximation for network rules only. Without a public
suffix list, other shared suffixes can still count separate tenants
as one party, missing a `$third-party` rule or applying a
`$~third-party` one. Cookie scope stays host-only.

## The index

`Filters::build` reads the lists twice: once to count the network rules,
so the index is reserved once at its size from the caller's budget, and
once to fill it. A rule is kept as `RULE_BYTES` (16): its key, its
line's place and length, its types, its party, whether it is an
exception and its list; its pattern, domains and case are read again
from the borrowed text when a request reaches it. So the index costs
`RULE_BYTES` a network rule, the lists' text being the caller's, and the
build allocates nothing else. Up to `MAX_LISTS` (8) lists of at most
`MAX_LIST_BYTES` (16 MiB) each are read; past either the build is
refused. The rules are sorted, the blocking rules before the exceptions,
each by key.

A rule's key is a token a URL it matches must hold whole: of the runs of
letters, digits and `%` in its pattern, one with nothing that could
lengthen it beside it (no `*`, and not at an end the pattern is not
anchored at), the longest, but `http`, `https`, `www`, `com`, `net`,
`org` and `js` only when there is no other. Its key is the run's FNV-1a
hash in lower case; a rule with no such run is keyed 0 and checked for
every request. A host-anchored rule whose pattern is a host name up to
its key's run is marked so: its key must be a token run of the URL's
host.

## A check

`Filters::check` takes the request's URL, its page's URL and its type
(`Kind`); a navigation is its own page. It splits the URL into tokens,
keyed as rules are, and its host into its token runs; for the key 0
and each distinct key of the URL it reads the rules under that key,
passing a host-marked rule whose key is not a token run of the host,
then those whose type or party does not fit, and reads the rest from
its line: its domains against the page's host, then its pattern
against the URL. An unanchored pattern whose key lies before any `*`
is tried only where the URL holds its key, that far into it; any other
is tried as its anchors say, an unanchored one across the URL. Each
rule is under one key, so a check reads each rule at most once.

When a blocking rule matches, the exceptions are read the same way,
and then, for a request whose kind is not `document`, the exceptions
that apply to `document` against the page's URL:
`@@||example.org^$document` allows every request of a page of
`example.org`. A matched exception allows the request; otherwise it is
`Blocked`, naming the rule's list and its line.

A check is bounded. `check` returns `Undecided` without reading a URL
or page URL past `MAX_URL` (4096 bytes). `check_within` admits longer
addresses up to the caller's byte limit and 32-bit token offsets. A check spends a unit for each rule it reads, each
byte of a rule's line it reads again and each byte it compares, and
past `MAX_WORK` (4 Mi) it stops `Undecided`. Reading a line costs a
bounded number of steps a byte: each step of it passes over the line
once, its options found in one pass from the right, an item read only
as far as its name. Both paths sort up to 256 host keys on the stack. The token
array holds at most half the larger address length plus one token of
8 bytes. Up to `MAX_URL` the array is on the stack. For longer addresses
`check_within` charges the caller's budget for one reusable array and
returns `Undecided` if refused. What a caller does with `Undecided` is
the caller's.

## The pinned lists

`pinned` compiles in EasyList and EasyPrivacy, the EasyList authors'
lists at the revision `data/README.md` pins by URL, length and SHA-256,
pinned upstream data (TRUST.md, "Pinned upstream data") committed byte
for byte beside their licence and attribution
(`data/LICENSE-EASYLIST`: td takes them under CC BY-SA 3.0 or later).
`tests/pinned.rs` holds the committed bytes to the pins, so an edit to
either file fails it; a pin moves only by the reviewed bump
`UPDATING.md` gives ("Filter lists"). `pinned::LISTS` is EasyList then
EasyPrivacy, 3.5 MiB of text in a consumer's binary, and
`pinned::INDEX_BYTES` (3 MiB) the budget their index is built in:
111,214 network rules at `RULE_BYTES`, 1.78 MB, measured; the test
holds the index within it.

Measured on the development host (`tests/pinned.rs`'s
`measure_pinned`, release build, under the load of other builds): of
the 140,030 lines, 109,815 blocking rules and 1,399 exceptions are read,
13 of them keyed 0, 24,609 element-hiding rules counted, and 30 regular
expressions, 306 unsupported and 2,814 inapplicable rules (nearly all
`$popup`) skipped. The index is built in 17 to 44 ms. A check of a
tracker or page URL takes 1.7 to 47 µs. A URL of 4,000 bytes written of
the lists' most frequent words, joined by `/`, `-`, `.`, `_` or `^`,
takes 0.5 to 2 ms and is decided, not `Undecided`, for an image, a
script and a navigation: the test holds that.
