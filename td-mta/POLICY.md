# Message interpretation and query policy

This freezes the remaining M02 policies for M06, M08 and M13-M16. It does not
implement a MIME parser or JMAP handler. [CONFORMANCE.md](CONFORMANCE.md) owns
the complete standard surface, [WIRE.md](WIRE.md) owns stable blob locators,
[Unicode data](../td-mime/UNICODE.md) owns Unicode inputs, and [CASES.md](CASES.md) owns
the acceptance case inventory. [RFC
8621](https://www.rfc-editor.org/rfc/rfc8621.html) defines property
shapes/defaults; the policies here select implementation choices and recovery
behavior within those contracts.

## 1. Bounds, raw preservation and errors

Offsets and lengths are checked u64 values; only bounded chunks become usize.
Every scan, replay, decode and comparison consumes ADMISSION.md work. Parsed
values stream to admitted output; no Vec or String grows with a message or
mailbox. Header source bytes use the existing header arena. MIME descriptor
cells remain at most 64 bytes; variable strings are source extents, not
strings owned per descriptor. RESOURCES.md's six decode rings,
parser/conversion scratch and fixed sort buffers cover the operations below.

header_bytes bounds the sum of all entity headers in one parse, including
the root exactly once. Count each recognized field's bytes, including its
line endings and folds, but exclude the empty separator line and body. A
tentative field name is not a header until a colon establishes its grammar;
visiting such bytes still consumes work, even if the line becomes body. SMTP
can check that root alone before later MIME work; this does not grant a
second header arena or a second allowance. Each fresh attached-message parse
applies the same aggregate bound. mime_depth counts the root as one;
mime_parts includes containers and leaves. The six locator stages are a
separate bound. Nesting in comments/quoted constructs is capped at 32.
Address recovery separately caps malformed nested angle brackets at 32.
Parsers use explicit frames. Header field names have the RFC printable-
ASCII-except-colon grammar; accept RFC 5322 obsolete SP/HTAB between the
name and colon without including that whitespace in the reported field name.
A line need not fit an I/O chunk. Boundary values follow RFC 2046's 1..70
character grammar. Parameter/field/address/ID lists stream within
header_bytes; there is no unbounded heap list and no silent prefix accepted
as a complete property.

Malformed input and resource failure are distinct. For raw reception, root
headers exceeding header_bytes are a declared message-size refusal before
acceptance (SMTP 552 5.3.4). Resource exhaustion is temporary. A malformed
header line is retained in raw bytes. The first line that is neither a field
nor a continuation ends headers and begins the body at that line's first byte;
a continuation without a preceding field likewise begins the body. An empty
line ends headers. EOF ends a recognizable header block with an empty body.
For file parsing, CRLF and bare LF are line endings; exclude two or one bytes,
respectively, at a header terminator or before a MIME delimiter. Bare CR is
data, never a line ending. Unfold either accepted ending before SP/HTAB. This
liberal file policy never changes the strict CRLF SMTP transport parser.
Imported/parsed messages support UTF-8 headers under RFC 6532 even though the
SMTP envelope lacks SMTPUTF8.

SMTP can store a message whose body exceeds MIME interpretation limits. Its
raw blob, stored metadata and mutations independent of parsed content remain
usable. A requested interpretation exceeding a structural limit returns a
serverFail method failure with description messageInterpretation, not a
fabricated empty body or a successful partial tree. Email/parse reports structurally unparseable/over-limit blobs as
notParsable; transient I/O/slot pressure remains a method resource error.
Email/get can still return an explicit projection of
id/blobId/threadId/mailboxIds/keywords/ size/receivedAt and top-level header
properties without parsing the body. A header normalization limit affects only
projections that need that header form. Download returns complete raw bytes.

Email/get has no per-object error, so an interpretation failure can fail a
whole batch. M14/M22 must make td-mail recover by fetching stored metadata
without derived fields, isolating failed objects in bounded single-ID fetches,
and showing an unreadable-content placeholder with raw download/export. Never
hide that email or substitute fabricated body/attachment properties. Likewise,
ordinary folder/date/keyword queries require no body interpretation. A content
search that needs an unparseable body fails explicitly; users can search
headers alone or inspect/remove the offending raw mail. This is a deliberate
resource policy and a compatibility limitation for MUAs lacking that recovery,
not an assertion that default projections always succeed. SearchSnippet/get
uses its standard null/null per-email fallback when interpretation is
deterministically unavailable; transient method resource errors remain typed.
Email/import uses invalidEmail for root message syntax/structural admission
refusal; raw SMTP retention is intentionally more permissive. No accepted raw
blob is rewritten to repair MIME or Unicode. ADMISSION.md owns partial Set,
response-spool failures and truthful resource error mapping.

## 2. Headers and character sets

Preserve original field capitalization/order in headers. Match names with
ASCII case insensitivity. Parameterized property names retain the request's
capitalization; without :all use the last field, with :all use every field in
wire order. Absence is null or [], respectively. Convenience fields use
exactly the RFC aliases, including the last Message-ID field for messageId;
thread-anchor policy in section 5 is separately defined.

Raw values exclude the terminating line ending, preserve leading whitespace
and folds, replace malformed UTF-8 using one U+FFFD per maximal invalid
subpart, and drop NUL. Remove NUL after UTF-8 replacement so its removal
never joins broken byte sequences. Text form unfolds an accepted line ending
followed by SP/HTAB, removes initial SP, decodes only properly placed RFC
2047 encoded words with known charsets, removes their encoded NUL/control
characters, then applies NFC. Whitespace between adjacent recognized encoded
words is ignored as RFC 2047 requires, including words whose malformed payload
produces replacement. Whitespace before a literal token or EOF is preserved.
For bad placement, context-forbidden Q characters or an unknown charset,
retain the whole literal token. Malformed payload of an otherwise decodable
word uses replacement and resumes.
Unfolding removes the accepted line ending, not the following whitespace.
Encoded words longer than RFC 2047's 75-character ceiling remain literal.
Decode adjacent words separately; do not join invalid split multibyte
sequences across words. Their invalid fragments produce replacement. An RFC
2231 charset*language qualifier uses the same known charset set; retain its
language as passive metadata without changing decoding. Accept a 1..8-letter
primary tag and optional hyphenated 1..8-letter/digit subtags; malformed
qualifiers remain literal. This is lexical validation, not a language-
registry lookup. Encoded-word token syntax still applies to charset aliases;
ansi_x3.4-1968 is a body alias only because its period is forbidden there.
No blanket trim changes trailing spaces or an initial tab. All decoding is
independent of chunk size.

Within a recognized encoded word, Q underscores become spaces and a valid
=HH pair becomes one byte. An invalid or short escape consumes only its =,
emits U+FFFD and resumes with the following payload bytes. B decoding uses
four-character groups: an invalid alphabet, misplaced/nonfinal padding,
nonzero unused padding bits or a short final group replaces that group with
one U+FFFD and resumes at the next group. A transfer fault first flushes any
incomplete charset sequence with replacement, emits the transfer replacement,
and starts fresh charset state. Thus fragments cannot join across faults.
After charset conversion, discard encoded U+0000..001F and U+007F..009F;
removing controls is not a decoding error. Malformed transfer/charset data
and I-JSON noncharacters set the decoding diagnostic. These header recovery
rules do not change body transfer decoding or versioned part locators.

Supported charset labels (ASCII case insensitive) are utf-8, us-ascii,
iso-8859-1 and windows-1252; aliases utf8, ascii, latin1 and cp1252 map to
them. Also accept ansi_x3.4-1968 for ASCII and iso_8859-1 for Latin-1. This is
the complete v1 label set; other aliases use the documented unknown-label
policy. ISO-8859-1 maps all bytes directly to their Unicode scalar, including
C1 controls. Windows-1252 maps its defined 0x80..0x9f characters to Unicode
and replaces undefined bytes 81/8d/8f/90/9d with U+FFFD. ASCII high bytes each
become U+FFFD. UTF-8 uses maximal-subpart replacement, including split
sequences. Unknown body charsets use the UTF-8 replacement decoder and set
isEncodingProblem. Absent charset reports the MIME default us-ascii. For
absent/ASCII labels only, a bounded prescan selects UTF-8 exactly when the
entire transfer-decoded body is valid UTF-8 and contains high bytes. This
fixed heuristic sets isEncodingProblem for the label mismatch; invalid UTF-8
falls back to the ASCII rule. Explicit Latin-1 remains Latin-1, including C1
values. Do not guess a locale, try other charset heuristics or normalize
bodyValues to NFC. Count the prescan and subsequent decoding against work
budgets. The original charset label remains visible in the part property.

JMAP requires I-JSON (RFC 7493): reject request strings containing unpaired
surrogates or Unicode noncharacters, including escaped forms. When
interpreting raw mail for JSON, replace noncharacters with U+FFFD before any
NFC step and record a decoding diagnostic (isEncodingProblem for body values).
This means U+FDD0..FDEF and each plane's FFFE/FFFF. Raw/part downloads remain
byte-exact. The standalone Unicode normalizer still follows Unicode's identity
behavior for such scalars; JSON representability is a separate mail projection
step.

All seven header forms are supported only in their RFC 8621 sections
4.1.2.1-7 allowed combinations. Forbidden combinations are invalidArguments
on reads and invalidProperties on structured creation. Addresses and
GroupedAddresses support quoted pairs, comments, groups, UTF-8 display names
and RFC 2047 placement; use the first comment immediately trailing the
addr-spec as a missing display name, including before a closing angle. A
comment after the closing angle is outside addr-spec and is not selected.
An explicit phrase, including an empty quoted word, takes precedence.
Recovery splits only at commas/semicolons outside quotes,
comments, angle brackets and domain literals; an otherwise unparseable
nonempty item becomes {name:null,email:unfolded trimmed item}. An unmatched
construct consumes the remaining item, not an unbounded search for a closing
token. Boundary scanning retains empty items for group/separator
interpretation; never invent a recovered empty email from them. Parsed
display names receive NFC; stored/rendered addresses never authorize SMTP
recipients. The stricter outbound addr-spec/envelope validator rejects
malformed recovered addresses and CR/LF/NUL rather than sending them.

Address/group assembly recognizes a group only when the first unprotected
colon outside an active named group follows a complete nonempty phrase.
The suffix is that group's first mailbox item. Invalid group-name syntax
leaves the whole item for fallback; a second colon inside a named group
never creates a nested group. Close a missing final semicolon implicitly
at EOF as best-effort recovery. A stray semicolon processes the preceding
item and ends any unnamed run; empty/CFWS-only items create no mailbox or
unnamed group. Commas/null slots keep consecutive ordinary mailboxes in one
unnamed group. Raw fallback trims ASCII SP/HTAB/CR/LF at its edges before
later unfolding, keeps internal bytes, and suppresses an empty result.
Work and nesting limits retire the whole field instead of invoking raw
fallback. All parsed group/mailbox events remain provisional until the
entire field completes.

Address email projection removes grammatical CFWS from parsed addr-spec
and unfolds it; raw fallback uses the edge trimming above, unfolds and
repairs invalid UTF-8. Replace noncharacters and record encoding faults in
both modes. Preserve address case, quotes, quoted pairs, domain brackets,
literal controls and encoded-word-looking text without NFC or RFC 2047
interpretation. Later JSON escapes controls; SMTP validation remains the
separate authority boundary. Display-name decoding and NFC are distinct.

Keywords and List-Id Text retain the unfolded source spelling, including
quotes, quoted pairs, comments, separators and angle brackets. Only
initial SPs are trimmed. Decode whole phrase atom words with the
stricter RFC 2047 Phrase alphabet and actual LWS/field boundaries on
both sides. Comment words use Comment syntax; nested parentheses and
whole quoted pairs may bound them. Finish the entire escaped UTF-8
character, or its maximal-subpart replacement, before admitting a
following word. Quoted strings and escaped bytes cannot begin encoded
words. Decode from the original octets before NFC; decoded punctuation
never changes placement. Suppress pure LWS only between recognized
adjacent words in the same source context. Unknown encodings and
malformed/incorrectly placed candidates remain literal. Unclosed
quotes/comments retain their lexical context to EOF rather than
inventing a close; nesting above 32 refuses the field with an
interpretation-limit error. This is a display recovery policy, not
structured creation validation. List-Id stops admitting words at the
first unquoted, uncommented opening angle bracket, including all
identifier bytes and any malformed suffix. It does not validate,
canonicalize or authorize a list ID. Both grammars use the existing
literal/encoded scalar filtering and NFC.

Content-Type and Content-Disposition Text use the same fixed original
quote/comment state, admitting encoded words only within comments. Preserve
type/disposition tokens, parameter names, ordinary and extended values,
percent escapes, continuation spelling, quotes and quoted pairs literally
before the common scalar filtering and NFC. RFC 2231 decoding and the
filename/name encoded-word compatibility rule below belong to derived part
metadata, not this Text form. Parentheses inside quoted parameter values
cannot open comments. Malformed quotes/comments retain their state to EOF;
comment nesting above 32 refuses the field. This display projection does
not validate MIME syntax or establish a boundary, charset or filename.

Phrase display names omit comments and leading/trailing grammatical CFWS;
nonempty CFWS between words becomes one SP. Adjacent raw tokens with no
CFWS concatenate. Decode only whole atom words with RFC 2047 Phrase syntax
and valid immediate LWS/field-boundary placement, inspecting the whole
field's neighboring bytes. Preserve invalid placement literally as strict
recovery; encoded-looking quoted strings are always literal. Suppress a
pure LWS gap only between adjacent recognized encoded words, never a
comment-bearing gap. Unquote quoted words and unfold after quoted-pair
decoding. A sole quoted word ignores dropped NULs when trimming SP/HTAB at
its resulting edges; mixed-word phrases retain quoted interior whitespace.
Drop literal NUL, preserve other literal controls, and replace
noncharacters. The word decoder drops encoded controls and repairs encoding
faults; spaces produced by encoded words are preserved. Apply NFC only
after this name projection, with JSON control escaping at serialization.

Fallback comment names remove only the selected comment's outer parentheses;
nested parentheses remain display data. Unquote and unfold literal content. As
an explicit best-effort display policy, trim outer grammatical LWS and
collapse interior grammatical LWS to one SP; preserve escaped and decoded
spaces. Delay a collapsed separator until another scalar survives filtering.
Decode only original contiguous unescaped RFC 2047 Comment words, separated
from adjacent ctext/encoded words by actual LWS. Nested comments and whole
quoted-pair tokens may directly bound a word on either side (RFC 2047 section
5(2)); their original grammar establishes placement. An escaped byte itself
cannot start a word, and unquoting/decoding cannot manufacture syntax.
Suppress pure LWS only between recognized words. Use the same literal/encoded
scalar filtering as phrase names, followed by NFC. This projection neither
chooses a fallback comment nor overrides an explicit phrase.

MessageIds parses complete RFC 5322 msg-id lists, removes grammatical CFWS
and outer angle brackets, and returns null for an invalid list. For
References and In-Reply-To also accept their RFC 5322 section 4 obsolete
forms and discard obsolete phrases while retaining msg-ids. Whitespace
inside quoted strings or domain literals is data, not grammatical CFWS.
Other malformed text still invalidates the field rather than accepting a
convenient prefix. Date uses RFC 5322 date-time including its obsolete
numeric/year/zone rules; malformed or out-of-range dates return null.
Convert valid numeric offsets without local timezone dependence; -0000
retains the unknown-local-offset meaning. Second 60 is emitted only at a
positive insertion in the approved IANA pin after UTC normalization;
unknown-zone forms retain their UTC clock by RFC 5322 convention. Unlisted
or unrepresentable second-60 values remain unverified; the JMAP adapter
returns null for that derived Date with an internal unverified-leap
diagnostic, preserving raw headers and parsed components. No leap component
is clamped or rolled into another minute. The pin's expiration does not
erase historical insertions or establish future absence; updates are
reviewed git changes. The exact input and cold validation contract are in
../td-mime/leap-seconds/README.md.

The URLs form parses RFC 2369 lists and returns null for invalid input.
Validate the complete list; do not apply RFC 2369's SHOULD-ignore-tail
client recovery to expose a prefix from a malformed field. Raw remains
available. Strip surrounding CFWS/brackets and internal SP/HTAB or admitted
folds; preserve literal URI spelling. Use the ASCII RFC 3986 generic URI
grammar, including valid percent escapes, with no scheme-specific execution
or usability checks. Exact List-Post NO with surrounding CFWS maps to an
empty list; NO in other fields is not a URL. This is an explicit mapping
for RFC 2369's nonposting marker. These forms never fetch a URL. RFC
date/header parsing does not broaden SMTP envelope grammar. Header values
unsupported by a form remain readable as Raw.

Content-ID field values require exactly one bracketed identifier under the
existing strict resident MessageIds token/CFWS grammar, as the single msg-id
in RFC 2045 section 7. Validate the complete value before projecting text;
empty values, multiple identifiers, phrases and malformed tails reject the
whole value. Unbracketed values and local-only labels such as <logo> are
malformed, even if some clients use them; no permissive fallback is selected.
Remove outside-token CFWS and surrounding angle brackets for
RFC 8621 section 4.1.4's cid value. Preserve quoted spelling, escapes,
original case and decomposed Unicode; existing identifier conversion unfolds
inside tokens and replaces noncharacters with an encoding diagnostic.
Encoded words stay literal. A parsed label establishes no uniqueness,
reference resolution, URL access, source authorization or publication proof.
Raw headers remain available; first-valid selection and retained output
admission are separate.

Content-Language field values use RFC 3282 section 2's ABNF comma-separated
list and RFC 3066 section 2.1 tag spelling, with CFWS around contiguous tags.
Empty elements (leading, trailing or repeated commas) are rejected; the older
RFC 822 list shorthand's empty-element allowance is not accepted here.
Require at least one tag and validate the complete selected value; a valid
prefix does not survive a malformed tail or interpretation refusal. Preserve
order, duplicates and original case as passive metadata; no registry, locale
preference, quality weight or charset inference follows. Raw headers remain
available. Field discovery, duplicate-field selection and retained JSON
composition must separately establish their complete-source/output authority.

For resident MIME CID/language metadata, select the first completely valid
field of each kind; skip malformed needed occurrences independently. Later
duplicates remain in raw headers and are scanned without interpreting their
values. Missing or entirely malformed fields have no selected value. Never
expose a valid prefix from a malformed single CID or language list. Nesting,
raw-header bounds, incomplete resident prefixes, job and interpretation
refusals retire the whole selection; later duplicates cannot rescue them.
The scanner must establish the complete header boundary before any selected
field is visible. Passive raw field extents grant no retained value or
publication authority; subsequent projection uses original allowances.

Content-Location surrounding-CFWS selection prefers greedy leading CFWS and a
complete terminal CFWS suffix beginning with SP/HTAB or an admitted fold.
After leading CFWS, parentheses adjoining URI bytes stay literal. Partial
optional CFWS or an optional comment with malformed syntax or nesting beyond
32 stays in the URI spelling; it was not selected as grammatical comment
content. After a malformed/over-nested optional comment or malformed fold
probe, keep the whole remaining suffix literal, including inner comments and
trailing whitespace. A funded plain scan reaches EOF without reselecting its
interior. Leading CFWS syntax or nesting failure rejects the field. Work or
internal failure never becomes literal fallback. Each probe and replay uses
the same original interpretation allowance. This explicit ambiguity policy can
remove intended leading URI parentheses or a whitespace-separated terminal
parenthesis run; percent-spell such URI characters to preserve them. Raw
headers retain every original byte. Empty selection remains subject to
complete-field presence policy; selection alone validates no URI, folds or
encoded-word placement. The shared selector implements this boundary rule;
the complete authorized field composer tries encoded-word placement only
across the entire selected spelling. Adjacent words require an original wire
whitespace gap. Unknown, oversized, touching or mixed word spellings request
whole literal URI-reference validation and replay, preserving all markers;
no recognized prefix is decoded before fallback. A recognized run preserves
decoded spaces, non-ASCII and decomposed spelling without URI validation or
normalization. Job/interpretation refusal never permits fallback. Empty
references remain a separate field-presence decision. Field discovery,
retained location JSON, label matching and publication remain separate work.

Resident Content-Location metadata selects the first completely valid field
under the complete authorized location policy, including an empty reference.
Skip malformed needed occurrences; later duplicates remain raw and are scanned
without interpreting their values. Malformed leading CFWS, folds or literal
URI syntax are source rejections only. Nesting, raw-header limits, incomplete
resident prefixes, job/interpretation and internal refusals retire the whole
selection and cannot be rescued by a later occurrence. Consuming malformed
syntax returns only original live allowances after fresh admission, never
field validity or metadata. A complete raw scanner boundary is required
before any selected extent or diagnostic becomes visible. Its existing
non-header body boundary rule remains authoritative. Retained JSON, matching,
null mapping and whole response publication remain separately admitted.

RFC 2231 MIME parameters support percent decoding, charset/language prefixes,
and numbered continuations beginning at zero without gaps or leading zeros.
A malformed extended name (including leading zeros, numeric overflow or extra
suffix bytes), duplicate segment numbers or malformed percent escapes
invalidate that base name's entire extended candidate; do not concatenate an
attacker-selected subset. Duplicate single extended values and mixtures of
single and numbered forms also invalidate that family. A complete series of
unencoded numbered values has the same priority as an encoded continuation
family. Validate the complete field and every selected section before choosing
a family. Charged replay must establish exactly one section at each index;
maximum index and count alone do not prove uniqueness. A rejected extended
family may fall back to the first ordinary value; whole-field syntax, nesting
or work/aggregate refusal retires the entire selection. Exhausting the
shared email interpretation allowance blocks all later projections using it.
A job-meter refusal retires the selector without exhausting that allowance. Do not replace work refusal with a section-count cap and ordinary
fallback; the configured shared allowance bounds interpretation work.

For each of boundary, charset, name and filename, prefer a complete extended
family over the first ordinary value. Later boundary/charset admission applies
to that selected value and does not reconsider its ordinary sibling. Thus an
extended boundary can differ from the one a parser ignoring RFC 2231 chooses;
syntax selection is not a claim of agreement about multipart structure.
For display names, prefer a valid extended filename,
then ordinary filename, then valid extended Content-Type name*, then ordinary
Content-Type name. Ordinary filename/name accept properly placed RFC 2047
encoded words as a compatibility rule. For an ordinary quoted value, use
original quote edges or actual unescaped LWS on both sides of a complete
contiguous word, with the RFC 2047 Text payload alphabet. Raw quoted pairs
inside a candidate reject it; an escaped marker or separator cannot create
placement. Preserve leading/trailing quoted whitespace and suppress only
pure original unescaped LWS between recognized words. Unknown, malformed,
incorrectly placed and over-75-byte words remain literal. Extended/numbered
values never gain word placement from their decoded or joined spelling.
Literal parameter scalars drop NUL, retain other controls and replace
noncharacters with a diagnostic before NFC; percent-introduced RFC 2231
controls use that literal policy. Only RFC 2047 words drop their whole encoded
control set. For duplicate ordinary parameters use
the first complete value. Never use a supplied name as a filesystem path.
Header names/values generated from JMAP must reject injection; only the serializer adds folding
and delimiters.

Extended parameter values admit quoted wrappers as a compatibility rule:
unquote and unfold logical folds first, then require charset'language'
delimiters for initial encoded values and complete percent triplets within
each encoded section. Accept either hexadecimal case. The octet cursor
preserves empty labels without choosing a charset. Later conversion uses
explicit UTF-8 replacement recovery for an unknown or empty label, with a
diagnostic; this recovery does not assign an RFC charset default.
Language is passive metadata with
the same lexical tag rule as section 2, without registry lookup. Unencoded
sections remain literal. Encoded later sections may follow an unencoded zero
without declaring charset/language information; requiring an encoded zero
is conditional on that information being supplied (RFC 2231 section 4.1).
Mixed sections share one charset state, including literal UTF-8 source bytes
in unencoded sections when an initial label declares a single-byte charset.
Complete field UTF-8 admission proves raw syntax, not a replacement charset
for the derived byte value. The declared charset remains authoritative for
that whole value; valid single-byte mappings set no encoding fault solely
because another interpretation would display different text. The separate
body prescan/default policy does not apply to display parameters.
Unlabelled display values use native UTF-8 conversion with replacement for
malformed data, including encoded sections following an unencoded zero; this
is display recovery, not an RFC charset default. An explicitly empty label
is admitted RFC 2231 syntax but unsupported charset evidence and sets the
recovery diagnostic even without data; absence of a label in native display
syntax does not. Charset conversion diagnostics
and rejected-family diagnostics remain separate until the metadata owner
combines them. Scalar filtering and ordinary encoded-word compatibility do
not apply during literal charset conversion;
percent triplets cannot span sections. Quoted spaces and other forbidden
extended logical bytes require percent encoding. Neither unquoting nor
percent decoding creates encoded-word placement authority. Scalar control
filtering and NFC belong to display metadata after complete candidate
validation; boundary comparison retains its separately admitted ASCII octets.

## 3. MIME and stable transfer decoding

Root Content-Type defaults to text/plain; a missing child type in
multipart/digest defaults to message/rfc822. Use the first syntactically valid
Content-Type/Content-Disposition/Content-Transfer-Encoding field, ignoring
later duplicates; the full raw header list remains visible. Types, disposition
tokens and recognized encodings compare ASCII case insensitively.

Metadata field syntax is strict: empty parameters and trailing semicolons are
malformed, and each value must be a complete ASCII MIME token or admitted
quoted string. Quoted strings and comments must contain well-formed UTF-8;
any invalid byte makes that occurrence malformed, including legacy unlabelled
8-bit values. Unquoted non-ASCII or embedded spaces are also malformed.
Validate the complete field before retaining its head or any parameter. Skip
a malformed occurrence rather than repairing its tail into a different type,
boundary or charset. Nesting, raw-header limits, truncated resident prefixes,
job-work and aggregate interpretation limits retire the whole metadata
selection; neither a later duplicate nor a default may turn a refusal into
success.

For example, `text/html; charset=UTF-8;` is malformed and cannot override the
root default; a later valid occurrence may be selected. Preserve this
first-valid rule even when another parser retains its first occurrence:
malformed `multipart/mixed; boundary="a";` followed by valid `text/html`
selects text/html here, while a tolerant client may see multipart. With no
valid type, the default can likewise collapse malformed multipart into one
text leaf. The complete raw list remains available; syntax acceptance does
not promise that another MIME parser chooses the same structure.

After skipping every malformed Content-Type occurrence, apply the same
context default as for a missing field: text/plain normally and
message/rfc822 for a multipart/digest child. The digest-child choice is an
explicit recovery rule. RFC 2045 section 5.2 recommends text/plain for an
invalid type; a parser following that recommendation inside a digest can
therefore see a text leaf where td sees an embedded message. Preserve the
complete raw header list and do not claim parser agreement for this case.

Quoted syntax retains the existing obsolete ASCII control and quoted-pair
admission (API.md section 1.32). Derived metadata separately checks boundary
characters, charset labels and display-text control filtering; lexical
success alone does not validate any of those values.

Emit type and disposition tokens lowercase; parameter charset value retains its
spelling. Part IDs are decimal preorder ordinals starting at 1, counting
containers even though multipart partId/blobId are null. Ordinals are Strings
without leading zeros and stable for unchanged bytes under this parser
version. Leaf size counts exact transfer-decoded octets; multipart size counts
its identity body extent including its own delimiters and child headers,
excluding an enclosing delimiter's preceding CRLF. Never substitute a sum of
leaf sizes. Unknown transfer tokens retain the identity rule with a
diagnostic. So does base64/quoted-printable on a multipart container, which
RFC 2045 section 6.4 forbids but some senders emit: never decode it into a
new implicit locator stage. A body really encoded as base64 then has no
opening delimiter and is notParsable; one really encoded as
quoted-printable keeps literal delimiter lines and is read undecoded.

Match a boundary prefix immediately after the leading -- at a line start, as
RFC 2046 section 5.1.1 recommends. Suffix -- means close; otherwise the line
is an opening delimiter. Ignore other suffix bytes with a diagnostic,
including bytes after a closing --. If multiple active boundaries match, the
outermost wins and terminates intervening children; such prefix collisions are
invalid MIME but their recovery is deterministic. Strip the preceding accepted
line ending from the previous part extent as WIRE.md specifies. Ignore
preamble/epilogue for body lists but preserve them in raw files. A missing
closing delimiter ends the last child at enclosing boundary/EOF with a local
diagnostic. A multipart without a valid opening boundary is notParsable; do
not mint arbitrary p1 extents to pretend that container was a leaf. A root
body with no multipart structure may be empty. Do not recurse into
message/rfc822 or message/global inside bodyStructure; Email/parse handles
those authorized leaf blobs in a fresh context.

The following decoding defines the octets of every issued p1/p2 blob ID. Do
not change it under those locator versions:

- Identity: 7bit, 8bit, binary and unknown transfer tokens copy bytes exactly.
  Unknown tokens set the body-value encoding diagnostic.
- Base64: ignore SP, HTAB, CR and LF. Discard other nonalphabet bytes and flag
  a problem. Decode full quartets. The first '=' terminates the alphabet; two
  pending sextets emit one byte, three emit two, one emits none. Validate
  expected padding count and zero pad bits; bad/missing padding or a single
  trailing sextet flags a problem. After the first '=', ignore remaining
  bytes; unexpected non-whitespace/non-required-padding bytes flag a problem.
  At EOF without padding decode a two/three-sextet tail and flag missing
  padding. A complete unpadded quartet is valid.
- Quoted-printable: decode =HH case insensitively. An equals sign, optional
  SP/HTAB transport padding, then CRLF is a soft break. Accept the same form
  ending in LF or EOF as a soft break with a diagnostic. In particular, a
  dangling equals sign is dropped: a part delimiter may have consumed its
  following CRLF. Other equals sequences emit the equals sign literally, then
  resume at the following byte with a diagnostic. Drop literal SP/HTAB at an
  encoded line end (CRLF, tolerated LF, or EOF); encoded =20/=09 remain data.
  Preserve hard line endings and all other literal bytes. A bare LF or
  prohibited literal/control byte is diagnosed. Determine a whitespace run's
  end by bounded lookahead/replay, not a growing pending string. Nested
  sources restore bounded per-stage source/decoder checkpoints, as
  RESOURCES.md specifies; never restart from the root's beginning for each
  whitespace run. All extra reads/steps are charged.

Blob downloads apply only transfer decoding, never charset conversion, NFC,
NUL removal or line-ending conversion. Body values additionally apply
charset decoding and CRLF-to-LF conversion, with true isEncodingProblem for
unknown or malformed transfer/charset data. maxBodyValueBytes=0 means
unlimited by that argument; disk/work caps still apply. A positive cap stops
at a UTF-8 scalar boundary and sets isTruncated only if text remains. For
HTML, back up to the last position outside a tag when a cap lands inside
one, using a bounded streaming tag/quote state. Every literal < outside a
tag opens one; an unquoted > closes it. Within a tag, matching single/double
quotes delimit quoted spans; backslash has no escape meaning. Quotes open
anywhere inside a tag, including malformed attribute names or unquoted
values. This lexical rule can disagree with an HTML tokenizer; it has no
special comment, raw-text or entity interpretation and offers no
valid/balanced HTML guarantee. An incomplete tag is preserved if the entire
value fits: backing up applies only when text actually exceeds the cap.
Continue bounded validation/counting as needed to establish flags and sizes
before success.

Use RFC 8621 section 4.1.4's suggested parseStructure algorithm for the
initial textBody/htmlBody lists, implemented iteratively. Pin its fallback
between plain/HTML alternatives and related/inline-media behavior with the
RFC's A..K example. Derive attachments depth-first by the RFC's two
conditions, without duplicate entries. hasAttachment is true when this list
contains a part whose disposition is not inline; no hidden CID-image heuristic
in v1.

In nested alternatives, an already disabled text/HTML channel stays disabled
in the child scope; never append through a null channel or resurrect it there.
Alternative fallback copies only the current container's new entries when
both channels are enabled in that scope. A child's local channel suppression
does not change its parent scope. Derive attachments from final body-list
membership after all fallback, preserving both RFC conditions even for leaves
that a suppressed channel could not display. This makes the suggested
JavaScript's null-channel case explicit rather than dropping an unlisted leaf.
For alternative > mixed > [plain, image], outer fallback puts both leaves in
both body lists, so final attachments is empty. The suggested script's
provisional image append is not retained after that fallback.

Preview uses the first textual entry in textBody, falling back to the first
textual entry in htmlBody when textBody has none. Inline media is skipped.
The selected entry's actual text/plain or text/html type determines whether
HTML extraction is needed; textBody can contain HTML through alternative
fallback. Preserve each list's order rather than preferring a later plain
part over an earlier HTML part in the same displayed sequence. Selection
is metadata-only: an empty chosen part yields an empty preview, and later
parts are not concatenated or tried after a decoding/admission refusal.
If neither list has text, the preview is empty. It contains the first 256
Unicode scalars of the chosen display text under the projection rules below,
with no attachment metadata appended.

For structured creation, generate missing Message-ID and Date once before
publication. Message-ID is <td-mta.HEX@HOST>, with 32 lowercase entropy hex
digits and the configured primary mail hostname; bound collision retries to
32. Date uses the injected current UTC instant, whole seconds, English RFC
5322 weekday/month spelling and +0000. Emit MIME-Version: 1.0. Account for all
generated headers in the encoded size reserve. Retry/restart or transmission
copying must not regenerate them.

Follow the RFC's bodyStructure versus textBody/ htmlBody/attachments
alternatives and property exclusivity checks. Emit CRLF, UTF-8 text, ASCII
MIME headers with RFC 2047 display text, and RFC 2231 UTF-8 filenames.
Ordinary leaf data uses base64, 76 columns; multipart and message/rfc822
remain identity encoded. A message/rfc822 attachment must have legal 7bit/8bit
line structure; otherwise reject that structured type with invalidProperties
(the client can explicitly attach application/octet-stream). Boundaries are
'td-' plus 32 lowercase entropy hex digits, with at most 32 candidate retries.
Scan identity children for delimiter collisions including nested multipart
content; reserve/check total encoded message_bytes before commit. Bcc stays in
the stored original and is absent from the separately frozen transmitted
message as QUEUE.md specifies. No uploaded filename, header or boundary
request can inject generated envelope commands.

## 4. Search, sort and query state

### 4.1. Mailbox counts

Mailbox totalEmails and totalThreads count members and distinct member
threads. unreadEmails excludes both `$seen` and `$draft`; unreadThreads
counts threads with at least one such unread member in this mailbox. This
uses RFC 8621's permitted mailbox-local definition, including for Trash.
A thread's unread members elsewhere do not change this mailbox's counts.
One snapshot supplies every count of an answer.

### 4.2. Queries and state

The td-mail query profile accepts one `text` operand with
mailbox and received-date conditions. It searches all root From/To/Cc/Bcc/
Subject occurrences, MIME filenames and text parts, including text attachments;
address names and mailbox strings are separate searchable fields, decoded
through the supported address projection rather than the public Text form.
HTML uses the shared extraction below. Identity-encoded `message/rfc822`
attachments are parsed as separate message contexts, including their own
address/subject headers, filenames and text parts. At most six embedded
message boundaries are followed; multipart depth remains independently
bounded inside each context. Part counts and raw header bytes are aggregate
across the outer message and every embedded context, as are the original
work allowance and header interpretation budget. Bodies remain streamed;
search does not publish nested blob locators. Transfer-encoded embedded
messages, unknown transfer encodings and other `message/*` types still refuse
the query as messageInterpretation, even if earlier fields matched. Empty
text needs no content interpretation.
The broader filter inventory below remains reference scope as CONFORMANCE.md
specifies. No missing source is reported as a nonmatch.

All standard filters in CONFORMANCE.md are required. No inThread extension is
accepted. An unknown filter property/operator returns unsupportedFilter; wrong
JSON shape/type returns invalidArguments. AND/OR/NOT follow RFC 8620, with
AND([])=true, OR([])=false and NOT([])=true. Filter depth uses json_depth and
total nodes use json_tokens. Arrays of mailbox/identity/email/thread IDs are
bounded by objects_per_method. A text operand is at most 4096 UTF-8 bytes, at
most 64 tokens/phrases; each token's decoded text fits that same total. Bound
distinct text operands to 64 per method. Valid filters beyond these compiled
complexity limits return unsupportedFilter before scanning; do not evaluate a
prefix. All standard scalar date/size comparisons use exact values:
before/maxSize exclusive, after/minSize inclusive. Threads in keyword filters
include all live account members, independently of an inMailbox condition.

For text/from/to/cc/bcc/subject/body/header-value searches, split ASCII
whitespace or U+00A0 outside matched single/double quotes. A quote opens a
phrase only at a token's start and only when a matching close exists;
otherwise it is literal. An apostrophe within an ordinary word is literal. The
matching quote ends the phrase and must be followed by whitespace or end of
input. Inside a phrase, either quote character as data and backslash must be
backslash-escaped; no other escape is supported. Unescaped other quotes and
unsupported escapes return unsupportedFilter. Every token must occur; tokens
are substring matches, without stemming. An empty quoted phrase matches every
string, just like an empty unquoted operand. Outside phrases, backslash is
literal; a Windows path needing literal backslashes inside a phrase must
escape them as the RFC requires. Empty text matches the empty token set.
Compare Unicode scalars after ../td-mime/UNICODE.md's simple lowercase mapping. Do not
strip accents or promise sharp-s/ss or canonical-equivalence matching. Compare
the decoded field representation literally after simple lowercase; query
operands receive no implicit NFC. Header Text has mandatory NFC while
bodyValues does not. Therefore a decomposed query may not match a composed
header or body, even if they render alike. This quality limitation is explicit
and tested; a future equivalence policy needs an interpretation-version bump.
Phrase whitespace is collapsed to one SP in both query and searched text.
Ordinary field whitespace is also collapsed for matching; no phrase crosses a
field/body-part boundary. All tokens for a specific field condition may occur
in different instances of that field. text may distribute tokens across
From/To/Cc/Bcc/Subject and searchable body parts; body may distribute them
across searchable parts.

Decode valid encoded words and address display names before matching. Search
all instances of required headers, including Bcc in the stored original.
header:[name] tests existence; header:[name,value] requires an existing field
and applies the same text rules to unfolded/decoded header text; the public
header-form whitelist does not forbid internal search decoding. Body search
covers decoded text/* and message/* content. Recurse into message/rfc822 and
message/global as fresh message contexts under WIRE.md's six-stage limit,
including their displayed From/To/Cc/Bcc/Subject and text parts as separate
searchable fields. Other message/* types use their local
transfer/charset-decoded textual contents. Never follow message/external-body
URLs or extract binary documents. Exhaustion of a required nested parse is a
method error, never a nonmatch. Attachment filenames are included in text
search, not body search. Unknown charsets use section 2's fallback, never
silently skip their bytes. An unparseable body needed by a filter is a method
failure, not a nonmatch. A client may allow a partial answer instead: see
"Partial-search results".
Email preview retains at most 256 Unicode scalars of projected plaintext.
Collapse SP, HT, CR, LF, VT, FF, U+00A0, NEL, LINE SEPARATOR and PARAGRAPH
SEPARATOR runs to one SP, removing leading and trailing runs. Preserve other
Unicode whitespace; apply no NFC or case mapping. The cap may separate a
combining or grapheme sequence, but never splits a Unicode scalar. Replace
noncharacters and remaining C0/C1 controls (including DEL) with U+FFFD. If only one scalar position remains before a whitespace-separated
next word, omit that separator and the remaining suffix rather than end with
a generated space. Continue consuming the chosen source after the display cap
so later decoding or admission refusal cannot become successful preview data.
HTML sources first use the extraction policy below; literal markup is never
fed directly to this plaintext projection. Selection follows the body-list
rule above; native decoding and enclosing response admission retain the
original source and budget owners.

HTML extraction uses the shared bounded tokenizer specified by
[td-html/DESIGN.md](../td-html/DESIGN.md), not a renderer or sanitizer.
That document owns its tag/attribute, suppressed-context, separator, Basic
reference, malformed-input and diagnostic rules. Search and preview use the
same projection; BodyValues preserves original decoded HTML. HTML, Unicode
and token work all count against the enclosing scan budget.

SearchSnippet/get uses the same token matches, HTML-escapes &, < and >, and
adds only generated balanced mark tags. Subject is the full escaped subject
with matching spans marked, or null if unmatched. SearchSnippet may retain at
most 4096 (start,end) u64 scalar-ordinal span pairs per email in charged sort
scratch, merge their overlap, then replay the projected text and stream the
escaped result. Ordinals are before lowercase mapping; one-to-one scalar case
mapping needs no retained UTF-8 byte-offset window. If exact spans or
interpretation cannot be determined within those limits, return null for both
properties as the standard requires; do not publish a partial subject
highlight set. Preview chooses the first body match and grows surrounding
context while the final UTF-8 string, including escapes and mark tags, stays
at most 255 bytes; do not cut an entity/scalar/tag. If a matched span alone
cannot fit, return null for that preview. Filters with no positive textual
terms return both fields null. Missing emails use notFound. No fabricated
match highlights are permitted.

Supported sort properties: Mailbox sortOrder/name; Email receivedAt/size;
Submission emailId/threadId/sentAt/sendAt. Publish exactly those Email
options. Other properties, unknown explicit string collations or more than
eight comparators return unsupportedSort. Default or empty sorts are Mailbox
sortOrder ascending then name ascending, Email receivedAt descending,
Submission sendAt descending. Every sort ends with raw local object ID
ascending as the stable tie break, even when the requested primary comparator
is descending.

Default string comparison is lexicographic order of Unicode simple-lowercase
scalars from the pinned data, ignoring Accept-Language. Explicit collations
are i;octet and i;ascii-casemap as RFC 4790 defines them; advertise just those
two. The default Unicode-aware algorithm has no claimed IANA name. Numeric/
Boolean/date comparisons ignore the collation field as RFC 8620 requires.
Mailbox name matching uses a lowercase substring without query phrase syntax;
names obey RFC 5198 Net-Unicode and the FORMAT.md 1024-byte encoded ceiling.
Mailbox hierarchy depth is capped at 32 (root is one). sortAsTree/filterAsTree
follow RFC 8621 section 2.3, including ancestor comparators/eligibility.

Filtering, ordering, thread collapsing, anchor/position adjustment and paging
operate in that order on one pinned read view. collapseThreads retains the
first sorted matching email per thread. Thread/get orders members by
receivedAt ascending, then ID ascending. Date comparisons normalize instants
to UTC with checked arithmetic; receivedAt comes from durable receipt/import
metadata, never the mutable wall clock at query time. calculateTotal=true
counts the complete post-collapse result, even for limit=0, or leaves the
total out of a text search that takes too long ("Searches in steps"). An absent anchor
returns anchorNotFound, never the first page. Omitted query limit uses
query_page; larger limits return at most query_page with accurate position,
state and total. Include the response limit whenever the server selects or
clamps it, including an omitted request limit. Omitted get IDs enumerate all
objects only if the complete result fits objects_per_method, otherwise return
requestTooLarge.

Use streaming scans and bounded external sorts under ADMISSION.md. The sort
lease covers all runs, intermediate merges, collapse deduplication and snippet
span files; NFC itself uses no sort lease. Memory does not grow with matching
rows. Discarded indexes never change answers. A deterministic byte/work
ceiling returns serverFail; shared pressure or elapsed deadline returns
serverUnavailable. Neither returns a partial successful ID list (only a client
that takes a search in steps gets one, marked as unfinished), false total,
guessed ordering or empty match set.

V1 queryState is the ASCII concatenation q1_, type tag (two lowercase hex
digits from FORMAT.md), account (32), epoch (32), sequence (16, big-endian
hex) and interpretation version (eight hex digits, initially 00000001). Total
93 bytes; only Mailbox, Email and Submission type tags are issued. The global
sequence may conservatively change for irrelevant mutations. Equal tokens
promise stable matching/order only for identical query arguments under that
interpretation version; tokens need not hash query arguments. Any
parser/search/collation change that can alter results increments this version
and invalidates corresponding caches, even without a journal write. Versions
must not be reused for changed semantics. The current store schema binds
immutable Email projections to this interpretation policy. A version bump
alone cannot alter parsed headers, part IDs/structure, body lists or
hasAttachment for an existing Email ID. Preserve those derivations, or require
a separately reviewed offline migration to a new store schema that recreates
affected emails under new IDs and starts a fresh epoch before serving new
derivations. Such a migration must preserve raw bytes and reconcile all owning
references and immutable thread history; none is implemented or authorized by
v1. Refuse an incompatible upgrade until that migration exists. WIRE.md's old
locator decoding/validation still protects previously issued blob IDs.
Preview-only heuristic changes retain the RFC's explicit exception.
canCalculateChanges=false; well-formed supported queryChanges always returns
cannotCalculateChanges.

## 5. Immutable thread assignment

Use the stored thread anchors, never a body rescan or search index as
the source of existing assignments. Scan Message-ID fields in wire order. For
each field require a complete valid MessageIds list; skip a malformed field
entirely. Select the first valid nonempty field and its first ID, then check
its parsed length. If that ID exceeds 1004 bytes, store no anchor: do not
select a later ID or field. Strip grammatical CFWS and angle brackets,
preserving other interior msg-id bytes, including quoted-string data. No
domain/local-part case folding or Unicode NFC changes ID matching. UTF-8
msg-ids are accepted under RFC 6532 grammar.

For References, concatenate complete valid lists from all fields in wire
order, retaining source extents for only the last 32 IDs in a fixed ring. Then
do the same separately for In-Reply-To. Malformed fields contribute nothing.
Oversize IDs occupy their ring position but cannot resolve, so they cannot
make the lookback unbounded. Try References newest to oldest, then In-Reply-To
newest to oldest. The first matching live anchor wins; duplicates choose the
smallest raw Email ID. Use only anchors committed before this email's
creation, then insert its own anchor in the same creation frame. Creation
order is request order across earlier committed objects; if several creations
share a frame, validate sequentially against earlier creations in that frame
as well as the committed base. Never consult a later creation.

If References/In-Reply-To have no live match, try the email's own bounded
anchor ID as a final candidate, applying the same smallest-live-ID rule. This
groups duplicate deliveries and a sent copy's mailing-list echo without
overriding explicit reply references. No candidate means a fresh thread. No
late arrival merges existing threads; cycles, self-reference and duplicate
Message-IDs never rewrite assignments. Removing an email removes its anchor
atomically. A later arrival may therefore choose differently, but surviving
emails retain their thread IDs. An empty thread is destroyed when its last
live email is removed; a later reference does not resurrect it. Queue
historical thread IDs do not own live threads. Index loss cannot change the
choice. Missing capacity, I/O failure or work exhaustion refuses creation
temporarily; it must not masquerade as no anchor.

## 6. Import receipt date

For Email/import, an explicit valid receivedAt wins. Otherwise scan Received
fields in wire order (most recent trace first). Parse the final semicolon
outside quoted/comment constructs as the start of an RFC 5322 date-time; use
the first syntactically valid trace timestamp, not the maximum claimed clock
value across headers. If none parses, use the injected import clock. This is
imported metadata, not authentication of a sender's claimed trace. CASES.md
E06 must cover conflicting, malformed and missing trace dates.

## 7. Single-account copy refusal

Email/copy requires different source and destination accounts (RFC 8620
section 5.4). Each credential reaches one account, so no Email/copy could
succeed; the method is not implemented and returns unknownMethod. The generic
successful-copy rules retained in ADMISSION.md describe the protocol but are
unreachable. Blob/copy has
its own RFC 8620 section 6.3 contract and no such distinct-account
requirement.

## 8. Personal-account Mailbox rights

The configured personal account owns every stored Mailbox. The active
td-mail profile reports mayReadItems, maySetSeen, maySetKeywords, mayAddItems
and mayRemoveItems true. `$seen` and `$flagged` patches and replacement with
one existing account mailbox are implemented. Archive and trash are ordinary
moves to the client's configured folders. Session maxMailboxesPerEmail
remains null because storage can hold multiple memberships; the accepted
single-destination update is the narrower td-mail call profile. Empty/multiple destinations and
mailboxIds path patches are outside this td-mail call profile and return
invalidProperties. No move rewrites bodies or changes thread identity. For this td-mail-only
profile, maySetKeywords advertises starring; it does not promise arbitrary
keyword editing as the general RFC right would. mayCreateChild and mayRename are
true for every folder and mayDelete for roleless ones; maySubmit is false. The
Session reports isReadOnly false.
The permanent Inbox remains the reception target. Enabling future client
mutations requires implementing their methods and updating these rights with
matching tests; account ownership alone does not advertise unimplemented
operations. Mailbox/get reports rights from the same snapshot as its object.

## 9. Folder creation, change and deletion

Mailbox/set accepts name, parentId, sortOrder and isSubscribed, in a create
object and in an update. Names must be nonempty NFC UTF-8 of at most 1024
bytes, without control characters or Unicode noncharacters. No two folders with
one parent, or without one, have the same name: the second returns
invalidProperties for name; comparisons are case-sensitive. A parentId that
names no folder returns invalidProperties for parentId, and so does one that
would put a folder into itself or into one that lies in it. Any other property,
and a value of another kind, returns invalidProperties without a list. Invalid
objects have no effects on other accepted creations. A created folder has no
role; unless the object says otherwise it is subscribed and has no parent and
sortOrder zero. The Session's mayCreateTopLevelMailbox advertises creation.
mayDelete is true for roleless folders when the folder mutation endpoint is
active; current contents and children may still prevent deletion.
The client's configured archive/trash names select these ordinary folders.

An update changes one folder of any role, also the Inbox: a role goes with the
folder, whatever its name and place, and is not changed itself. An update that
leaves the folder as it was succeeds and makes no new state. The place in the
hierarchy and the name are decided on the state that the change is made to, so
two clients cannot together make a circle or a second folder of one name.

The active profile supports optional Mailbox ifInState and bounded create
batches. Empty/null update and destroy are harmless. A pure singleton destroy
may delete an empty roleless leaf. A protected role returns forbidden,
children return mailboxHasChild, and memberships return mailboxHasEmail;
absent local IDs and valid foreign-format IDs return notFound. Invalid ID
syntax refuses before effects. An update of more than one folder returns
requestTooLarge. Mixed create/update/destroy, multiple destroy IDs,
role editing and onDestroyRemoveEmails=true remain
unsupported. Explicit onDestroyRemoveEmails=false is accepted. Creation
references across calls are not part of td-mail's create flow; clients read
returned IDs or list mailboxes. A duplicate name is a refusal, not a second
folder and not a claim that a lost earlier response failed to commit.

## Senders in td-mail

td-mail shows the sender that From claims, and nowhere says that the claim is
true or false. The folder is the answer: a message that the policy of its
author domain disowns, or that leaves open which domain that is (DESIGN.md,
"Direct MX"), is in Junk, and td-mail shows it there like any other. It adds no
mark in the list or in the message. A mark would come late, for a reader who
already looks through Junk, and its absence elsewhere would read as a promise
that the server does not make: most mail in Inbox comes from domains without
a policy.

Of several From fields td-mail shows the last, and one it cannot read as the
text it is; so what it shows for such a message need not be what another
program shows. That is why these messages do not reach Inbox. Moving one there
is the reader's decision, and the server does not move it back. The results
themselves are in the message's Authentication-Results field and in the
`senderAuthentication` property, for whoever wants to look.

A DKIM signature counts only if it covers the whole body. With an `l=` tag a
sender signs the beginning alone, so that a mailing list can add a footer;
anybody else can add something as well, and a reader cannot see where the
signed part ends. Such a signature is `permerror`, in the
Authentication-Results field too, and does not authenticate the author. One
whose `l=` leaves out nothing passes like any other; empty lines at the end do
not count. The price is that a message with a list's footer, from a domain
that signs with `l=` and asks for quarantine or rejection, goes to Junk unless
another signature or SPF speaks for that domain, as it does without `l=`,
where the footer breaks the signature.

## td-mail permanent deletion profile

Email/set accepts a pure destroy array under fresh device Email-mutation
authorization. It refuses a nonempty create or update in the same request;
td-mail sends these separately. The request limit includes duplicate array
entries, while each distinct ID is mutated once. Valid generic JMAP IDs in
a foreign format and absent local IDs produce per-object notFound. Invalid ID
syntax refuses the method before effects. Output uses the original IDs and Email states;
only a known commit returns destroyed IDs. No role or Trash membership is
required: td-mail's explicit permanent-delete command chooses the target.
Mailbox removal rights already cover this operation. A message whose last
place goes is removed with its body and gives its bytes back to the quota.

## Partial-search results

The session advertises `https://timmydouglas.com/ns/mail-search-partial`
globally and for its account. A request must name it in `using` to permit
Email/query text search to continue past a per-message
`messageInterpretation` refusal. Without that opt-in, the same refusal
fails the whole method. This changes neither parser acceptance nor stored
search evidence, and the message's original body remains available.

An opted-in Email/query response includes unsigned `searchSkipped`: the
number of unsearchable candidate messages encountered while computing
that page, including the matched prefix preceding its requested position
and nothing behind a full page. Counts on later pages overlap and must not be
added together, except those of one search in steps. A positive
count makes the returned IDs explicitly incomplete; omit `total` even
when calculateTotal was requested. Position and ordering apply to known
matches. A page that ends before examining the remaining candidates
cannot certify those later messages as searchable, even when its own
count is zero. Non-search queries report zero.

Only the refusal of one message is skippable. Body integrity,
storage, deadline and the method's own work and output bounds still fail
the request. The original account, deadline and method meter remain in force;
skipping a message renews none of them. No unsearchable message
becomes an empty successful search row, a proven nonmatch or an
index-completeness receipt. The capability is an explicit query-mode
distinction; successful matching, ordering and immutable interpretation
versions are unchanged.

Each message that the index lacks is read under an allowance of its own,
taken from a larger one of the method; a message that exhausts only its own
is skippable like an interpretation refusal and is a `storageWorkLimit`
without the opt-in. The index holds a row for every message: one that cannot
be read to its end within its allowance keeps the fields collected so far,
marked incomplete. A search that matches those fields has found the message.
One that does not match counts it as skipped, or fails as `messageInterpretation`
without the opt-in; such a row is never a proven nonmatch. A match found
before a read ended is a match in the same way.

The td-mail client opts in only for text queries on an advertising
account, rejects unsolicited partial inventory, and shows known matches
with a persistent incomplete-results warning. Its filtered list responses
do not replace the unfiltered folder cache. CLI results and warning logs
expose the skipped count.

## Searches in steps

A text search may have to look at every message, so its time grows with the
account. Whether a message matches is found for a page first, and only what
the page need not have is bounded in time: the search looks on for five
seconds, or half of the time the request has left if that is less, and not
beyond half of the method's work meter. The other half is for the message it
is at then. The time begins once the index has named the candidates, and one
candidate at least is looked at. td-mail does one thing after another, so
five seconds is what a person may wait for their next wish; it is a twelfth
of what a request may take.

`total` of a text search is left out where the page is full and the count is
not finished within that, or a message cannot be searched; the count then ends
there. RFC 8620
returns a total only if asked for, and knows no answer for one that is too
slow; the page without it is the truth, and an error would hide the page.
A total that is given is exact. Queries without a text always give it.

The session advertises `https://timmydouglas.com/ns/mail-search-steps`
globally and for its account. A request that names it in `using` takes an
Email/query text search whose page is not full in steps. When a step ends
the answer has the matches it found and `searchNext`, a string that says where
it ended; so has one whose page is full. Without `searchNext` there is
nothing behind the page, unless its limit was zero. The client asks for what
follows with the same filter and sort, that string as `searchFrom`, and as
`position` the number of results before it, which the server does not count
again but answers with. Such an answer has no total. A step's `searchSkipped`
covers exactly the messages between the place it began at, or the beginning,
and the place it gives, or the end, so those of the steps add up. A
`position` without `searchFrom` is looked for as long as the request may take.

`searchNext` holds the time and id of the last message the answer covers. It stays
good when that message is removed, and mail that comes later does not shift
it. `searchFrom` is an invalid argument without a text, without the
capability, or with a time the filter excludes. Each step answers with the
state it began in.

Without the capability a page that is not full is looked for until the
request's deadline or work bound, which then fails the method: an answer
that is short for want of time never looks like a whole one.

## Direct-MX sender authentication results

Direct MX records its SPF, DKIM and DMARC observations twice from one
validated value, in the same publication transaction: as one RFC 8601
`Authentication-Results` field naming the receiver's configured hostname as
its authserv-id, and as rows of the tables `email_authentication` and
`email_dkim_signatures`. Each account's copy has its
own rows. Gateway, imported, JMAP
and failure-notice Emails have none.
During publication a validated direct-MX DMARC failure under an effective
quarantine or reject policy files the Email in the mailbox with role `junk`.
So does a `permerror` without an author, which says that From names no single
domain that can be read.
Every other result follows ordinary Inbox delivery. The receiver uses its
own result for the current transaction. SMTP success and quota checks apply
to both destinations.

The first such delivery to an account creates a subscribed
root Junk mailbox if the role is absent and records its creation in the
same change sequence as the Email. A conflicting root name is preserved:
the receiver chooses the first available name Junk (2), Junk (3), and so
on. An existing Junk role works under any name or parent. An account at
its mailbox-count limit with no Junk role receives the message in Inbox.

The field sits between the receiver's Return-Path and Received fields:

```text
Authentication-Results: mx.example.net;
	spf=pass smtp.mailfrom=example.org;
	dkim=pass (2048-bit key) header.d=example.org header.s=s1 header.a=rsa-sha256;
	dmarc=pass (policy=reject aspf=r adkim=r aligned=dkim policy-domain=example.org) header.from=example.org
```

SMTP reserves space for the longest possible trace. Stored message size and
mailbox quota include only the bytes written. Receiving
removes every supplied `Authentication-Results` field whose authserv-id
equals the receiver's hostname, ignoring ASCII case, or cannot be read
(RFC 8601 section 5); fields naming other servers stay below the local
trace. The receiver writes no `Received-SPF` field: RFC 7208 section 9
permits recording the result in Authentication-Results instead, and the
client address, HELO and envelope sender it would repeat are already in
the receiver's Received and Return-Path fields. Every `Received-SPF` in a
stored message was therefore supplied by the peer, even one naming this
receiver, and is untrusted; receiving keeps it below the local trace like
any other supplied trace field.

`email_authentication` has one row per direct-MX Email. `spf_result` is the
RFC 7208 result and `spf_domain` the MAIL FROM domain evaluated, or the
HELO domain for a null reverse path, when `spf_helo` is true and the field
names it `smtp.helo`; `none` means no applicable policy or
usable sender domain, and `temperror` includes DNS and local timeouts.
`dkim_complete` is false when the verifier could not examine every
signature within its work and time limits; the field then adds
`dkim=temperror (verification incomplete)`. A signature or key record that
exceeds a limit is `permerror`. Such a limit is the sender's choice, so it
never makes DMARC temporary: what was not verified does not authenticate.
Only a local or DNS failure on a signature that could align with the author
does. `dmarc_result` is the DMARC
outcome, `dmarc_author` the visible From domain and `dmarc_policy_domain`
the domain that published the governing policy. `dmarc_policy` is the
published disposition for the author. Subdomains inherit `sp` or `p`;
a distinct `np` applies when an author-domain lookup returns NXDOMAIN.
An inconclusive existence lookup yields a temporary result. Test mode
(`t=y`) lowers reject to quarantine and quarantine to none for filing.
The stored disposition retains its published value. The alignment modes are in
`dmarc_strict_spf` and `dmarc_strict_dkim`. `dmarc_aligned` names the
identifier, `spf` or `dkim`, whose alignment produced `pass`.

`email_dkim_signatures` holds up to four rows per Email in the order
examined: the author's own domain first, then the others from the one that
shares the most trailing labels with it, each in field order:
`result`, `algorithm`, signing `domain`, `selector` and `key_bits`, the
exact RSA modulus or Ed25519 key size. A valid 1,024-bit RSA signature
records `pass` and 1024. A DKIM domain or selector, or a DMARC domain, that
the field cannot state withdraws that whole observation: DKIM becomes an
incomplete report without signatures, and DMARC `temperror`; a DMARC pass
through DKIM alignment is withdrawn with the DKIM it rests on. The field's
DMARC comment states the requested disposition as `policy=`. A peer cannot
add rows, and rows go with their Email.

The receiver accepts DNS A-labels in From. A raw Unicode domain would need
IDNA conversion, which this SMTP profile lacks, and yields `permerror`.
Multiple mailboxes with the same domain can supply one author. Distinct
domains or multiple From fields are ambiguous and yield `permerror`, as do
a missing or malformed From and one that exceeds a limit: that too is the
sender's choice. These have no `dmarc_author`; a `permerror` with one is an
error in the policy that domain published. A
DMARC `pass` means an authenticated SPF or DKIM identifier aligned with the
author; `fail` means a policy was found and the evidence established
alignment failure; an absent policy yields `none`. For a missing or invalid
`p`, or an invalid `sp` or `np`, the receiver follows RFC 9989 section
4.10.1: with a valid reporting URI in `rua` it evaluates alignment under
the monitoring policy and records `dmarc_policy` as `none`; otherwise it
records a policy error. Reporting URIs are checked locally. The difference
between the RFC's two descriptions of a missing `p` is recorded in
[RFC erratum 9236](https://mailarchive.ietf.org/arch/msg/dmarc/PLyfRTXCYKRgss8WQonFqif0OkM/).

### Reading sender authentication over JMAP

The session advertises
`https://timmydouglas.com/ns/td-mta/sender-authentication` globally and for
its account, with no members. A request that names it in
`using` may select the read-only Email property `senderAuthentication`;
selecting it without the capability is `invalidArguments` (RFC 8620
section 1.8). The property is not a default. It is `null` for an Email
without a row, and otherwise states the rows of this section:

```json
{"spf": {"result": "pass", "identity": "mailfrom", "domain": "example.org"},
 "dkim": {"complete": true, "signatures": [
   {"result": "pass", "algorithm": "rsa-sha256", "keyBits": 2048,
    "domain": "example.org", "selector": "s1"}]},
 "dmarc": {"result": "pass", "author": "example.org",
  "policyDomain": "example.org",
  "policy": {"disposition": "reject", "strictSpf": false, "strictDkim": false},
  "aligned": "dkim"}}
```

Members mirror the row, in row order; an absent value is
`null`, `identity` is `helo` when `spf_helo` is true, and `policy` is
`null` when no policy governed. The property reads the Email's own
snapshot. A value the
schema should have refused, such as a name outside the field's alphabet or
a gap in signature ordinals, fails the request as storage corruption
rather than reaching the JSON writer or returning part of a result.
Email/set accepts no change to it. `Authentication-Results` remains
readable as an ordinary header property; clients should prefer this
property, which names only the receiver's own results.
