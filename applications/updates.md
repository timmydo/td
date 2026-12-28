# Updates

One part of `APPLICATIONS.md`, which holds the model, premises and
trust boundary and lists every part; read it first.

**The update model is source-distribution shaped**, and it is the one
td's architecture was already built for:

```
td update     git pull in the td checkout — recipes, pins, versions
td upgrade    run the machinery: build a new system image, and/or
              build the newest version of an application into it
```

**`td upgrade` requires elevation
(`applications/privilege-separation.md#elevation`); `td update` does
not.** Pulling a checkout changes what the machine *could* build and
nothing about what it runs, so it needs no authority. Building and
deploying an image is the archetypal machine-changing act, and on a
multi-user machine it is exactly the operation not every account may
perform — so it is an enumerated `td-authd` operation, `deploy-publish`,
with the built deployment pinned as a descriptor rather than a path.

This is Gentoo's `--sync`/`-u world` and Nix's channel/rebuild, not
Debian's fetch-a-package. It fits because **td ships no package format at
all** — the recipe graph *is* the distribution.

## Decisions that are expensive to change

**1. Packages are plain directories, not one image per package.** The
alternative — a verified EROFS per package, loop-mounted read-only the
way `root.erofs` already is — reuses a mechanism td has, but an image is
opaque: no file-level sharing between versions, and every update ships
the whole package. Directories keep sharing available, which is most of
what OSTree's efficiency actually was.

**2. Cut packages at stability boundaries.** The unit of transfer is the
package, so what is packaged together is re-shipped together. The
runtime/application split is the first cut and the most valuable; the
second is separating **large, rarely-changing data** — locales, ICU
tables, fonts, timezone data — from code that changes monthly. Shipping
an 800 MB runtime because a 200 MB application had a point release is the
failure this prevents, and re-cutting packages later means redoing every
recipe.

**3. The update unit is the package, never the image** — as a *design*
rule, even though today's delivery violates it (below). Nothing in the
launch path may assume that updating an application is a system
deployment.

## System updates and the applications inside them

**What exists, and it is the hard half.** A deployment is a bundle —
`{bzImage, initramfs.cpio, root.erofs, manifest}` — whose id is
`sha256(manifest)`, with the manifest carrying a SHA-256 per payload;
download admission authenticates a separate signed release index
(td-install/DESIGN.md §6). On the machine,
`td-boot publish` verifies and materializes it into
`td/deployments/<id>/`; `td/boot/current` and `td/boot/previous` are
symlinks naming two of them. At boot, `td-boot` prefers `current`, falls
back to `previous`, and requires every payload to match its manifest —
integrity, not authorship. A boot-attempt counter is decremented before trying,
`td-boot success` confirms a deployment that came up, and exhaustion
falls back. `/var` is a Btrfs subvolume minted once per machine by
`td-firstboot`, so it survives every deployment.

**Optional image delivery** is `td-net release`, specified in
`net/RELEASES.md`: signed indexes, a static object repository, streaming
acquisition and an offline verifier. It reconstructs the existing deployment
bundle and does not itself install it. It is independent of application
package delivery. The existing installer and boot transaction still own
publication and rollback.

**The consequence, stated as a table because it is the specification of
the work that is deferred:**

| | system update | application update — **today** | application update — **the goal** |
|---|---|---|---|
| unit | a deployment bundle | *the same bundle* | one package |
| carries | kernel, initramfs, `root.erofs` | everything, including every other application | one application, or one runtime |
| applied by | `td-boot publish` + reboot | `td-boot publish` + **reboot** | a pointer flip, no reboot |
| verified by | manifest payload hashes | the same manifest | a content hash against the recipe graph |
| rollback | `previous` selector, attempt counter | `previous` — so an application rollback is a **system** rollback, and can undo an unrelated security fix | repoint; state in `$HOME` untouched |
| covered by the attempt counter | yes | **not application execution** — `bootsuccess` requires the terminal but not Firefox. Firefox has a separate readiness-gated evidence unit for td-vmm, so broken application code or mutable per-app state cannot drive the counter down. Firefox's name resolves through the immutable application registry; the compositor receives the exact selected name as a service argument. The builder-authenticated launcher table is emitted but remains future table-driven discovery work | n/a |
| frequency | td's cadence | td's cadence | upstream's, which for a browser is far higher |

**What the deferred column needs** is a writable package root and a
pointer — every hard part (content hashes from the recipe graph,
generations, `rename`-into-place, extraction) is specified here and
exercised daily by host mode. What it does *not* have is the **authority**
to write a system location on a running machine, which is `td-authd`'s
(`applications/privilege-separation.md#elevation`) and is the honest
gap: "no new trust machinery" would be too strong.

**And that writable root has to appear AT `/td/store`**, which bounds
what the mechanism can be. A package's `PT_INTERP`, `RPATH` and the
spec's runtime path are absolute store paths, so a tree unpacked
somewhere else — `/var`, a home directory, anywhere — is a tree whose
binaries look for libraries that are not where they are. The deferred
tier is therefore a writable store presented at that path (an overlay,
or a writable mount the image's read-only one is a lower layer of), and
never a second location with a second name. Recording it because
"packages move to `/var` where Btrfs can reflink them" is the natural
next thought after `applications/updates.md#deduplication` and it does not work.

**Retention differs between the tiers, deliberately.** The root image
retains two and boots one — a machine cannot half-run two kernels, so a
deployment is atomic and `previous` exists for rollback rather than for
choice. A Flathub application and its runtime keep the same two
generations of their own, with a pointer selecting one
(`applications/updates.md#flathub-applications`). **The system runs one
thing at a time; applications run many.**

## Deduplication

If packages are built locally rather than downloaded, the delta
machinery a repository needs is unnecessary. That is right, and the
reason is worth getting right too: Btrfs does not deduplicate what they
share on its own. Nothing merges the extents of a freshly compiled
file, and inline deduplication is not a feature Btrfs has. **Content
addressing is what deduplicates** — an unchanged recipe output has the
same hash, so the store already holds it and it is not rebuilt or
re-stored at all, which is one copy rather than two merged after the
fact. `FICLONE` matters where the builder COPIES a store path into a
tree, which it must ask for explicitly and which `/var` being Btrfs
makes cheap; it is stronger than a hardlink there, since reflinked files
stay independent for writes.

Two things it does not merge. Deduplicating *storage* does nothing for
*build time*, which is the cost a source-built runtime actually has. And
it does nothing for the **reboot**, which is a property of where the
package lives rather than of how many copies of it exist.

## The credential manager

The personal password notebook td-pass and its portable protector workstream
are specified by `td-pass/DESIGN.md` and `td-secret/PORTABLE.md`. They
extend td-secret with a dedicated service backend. The portal may
request only a remembered mail credential through root mediation; it
receives no vault keys, browsing capability or unlock authority.

Unenrolled stores use the file backend: one per-user store at
`/var/lib/td/secrets/<uid>` beside the machine identity. `td-firstboot`
creates the master for an empty store; it inserts no credential. The
mode-0700 directory and mode-0600 files belong to the session's
dedicated portal UID (991 for human UID 1000); credentials use
ChaCha20-Poly1305 and per-application HKDF keys. Firstboot transfers
existing stores before human sessions, with a restartable root-owned
intermediate leaf; logical UID and credential bytes remain unchanged.
The file-backed master remains an interim backend: an offline disk
reader can recover it. This backend provides no TPM protection,
authenticated session lock or token recovery. Application registration
binds the installed name and its assigned UID to proven jail lineage. An
unconfined human connection has no application identity.

**Applications receive credentials, not encryption keys.** td owns the
`td.Secret1` interface on the activated `org.freedesktop.portal.Desktop`
service at `/org/freedesktop/portal/desktop`. `Retrieve(s name)` returns a
read-only descriptor containing that credential and a one-use receipt token.
The portal obtains `td.AppId` and `UnixUserID` from the broker for the unique
sender; the call has no application-identity argument. Unconfined, unknown,
wrong-uid and expired identities are refused. No application sees the store,
a master key, or a derived key. The upstream
`org.freedesktop.portal.Secret` keyring-key protocol remains unexported:
returning a credential through it would violate its contract.

`td-mail` defaults to `secret = "td-pass"`, whose exact account, configured
server URL and username select a remembered notebook binding. Its packaged
`/app/bin/td-secret get-mail` helper receives the descriptor, acknowledges
its receipt, and writes the credential to td-mail's captured stdout pipe.
Legacy `secret = "portal"` still selects the token-store credential by account
name. Neither client needs a cryptography dependency. The portal logs receipt
only after the same broker-authenticated connection acknowledges its one-use
token. The unenrolled td-vmm boot requires the exact supervised
`portal: TD-NOTEBOOK-WITHHELD app=mail name=main` refusal. This marker proves
that an authenticated request released nothing, not why the notebook was
unavailable. A receipt is liveness evidence, not authorization or cryptographic
proof of a client's read. The shipped helper and live transfer tests establish
read-before-acknowledgement ordering.

The provisioned configuration lives in the human's `~/.config/td-mail`,
mounted read/write into its jail. td-mail can set the placeholder up
itself. For an account whose server is an RFC 2606 example name, td-mail
still asks the portal for the credential, so the unenrolled boot's
refusal above is unchanged, but never contacts the server. Its window
says so, and `s` opens a two-field form (server host or `https://`
discovery URL, then address); the same form is offered when a connection
fails for a reason other than the portal, so a typing mistake is
corrected the same way. td-mail replaces exactly the server and address
lines of that `[account.NAME]` section, and only while the file still
holds the server and address td-mail is running with; it parses the new
text whole before writing it to a sibling and renaming it into place. A
legacy `[jmap]` section, a duplicated key, an inline table and an
offline session are refused, and the window says why. A
`password_command` that cannot run because the jail has no shell is not
a reason for the form: the server was never asked, so the window offers
none and says to replace that line with `secret = "td-pass"` by hand.
The password is never typed into td-mail.

An account may instead name `password_file`, a file td-mail reads itself,
with no shell. It is the owner's choice to step outside the store, not a store
that serves an application: the password rests unencrypted, with no token,
consent or portal receipt. The account's unjailed processes and SSH sessions
can read it, even while td-pass is locked; a jailed application without this
mount cannot. Nothing binds it to a server: a changed `well_known_url` or an
entry in the setup form sends it to the new server at once, where td-pass would
ask for a new approval. `secret = "td-pass"` is the source that guards these.
A relative name resolves against the configuration's directory, because the
jail mounts `~/.config/td-mail` at another path; beyond the application's own
state it holds only Downloads, which Firefox shares. `~` is not expanded and a
relative name may not climb out of that directory, so the key means one file in
and out of the jail. td-mail refuses anything but a regular file its owner
alone can reach, of at most 64 KiB, and names the path and never the bytes. A
file it cannot use is, like the missing shell, not a reason for the form: the
window says where td lets the file be.

When the portal refuses the credential,
the window shows the td-pass unlock and binding steps for notebook accounts,
or the legacy store enrollment and write steps for portal accounts, with the
refusal reason. `a` connects again; neither flow names a root path.

Firstboot creates an empty portal-owned credential store for explicit token
enrollment and writes a missing mail configuration in the human home. It
preserves existing configuration and provisions no placeholder credential.
It neither imports nor removes files from retired private app config paths.

**One-operation writer.** `td-secret set [--recovery] <application>/<name>`
reads 1..4096 exact bytes from redirected stdin and sends one immutable
sealed descriptor to the root authority. The listener admits only the human
session UID and pins the actual sender on every fragment. It fixes the
active application assignment. Physical Ctrl+Alt+Esc followed by W selects
the queued request, then root captures its immutable bytes. The complete target
and token role are presented before one fresh assertion; the matching commit
permits one atomic encrypted-record replacement. An existing session release
cannot authorize a write. Cancellation preserves that release; generation
teardown still clears it. Firstboot initializes only the empty
unenrolled store.

**Hardware enrollment and session release.** Physical Ctrl+Alt+Esc opens
the trusted screen, and its V the credential store's screen. There E
selects enrollment with a second recovery token; X explicitly selects
unrecoverability. Keep both tokens ready before a
two-token enrollment. Each creation and proof step has a complete immutable
prompt, including the remaining overall time when shown, before device I/O.
The operation has one 120-second deadline, not a renewed per-step allowance.
The exact PCR profile is SHA-256 PCR 7; measurements must be nonzero. This
checks recorded platform state, not coverage of a particular boot chain.
The stock direct-kernel td-vmm path has no measured-deployment policy and
remains unenrolled. Real-device timing is not established by VM fixtures.

Enrollment rotates and atomically publishes the master and all credentials
with primary/recovery metadata and the matching TPM-bound key. An existing
TPM-only store can migrate directly from its locked state; its old master
is unsealed only in the private worker. Token-enrolled stores cannot be
replaced by enrollment. Before enrollment and after any reported failure,
the compositor queries admitted read-only store state. An uncertain reply
never triggers automatic replay. A published token store remains locked
and requires a fresh unlock operation, including after successful enrollment.

On that screen U selects the primary token; T selects the enrolled recovery
token. Release
verifies a fresh assertion bound to the immutable displayed operation before
TPM unseal and volatile publication. Escape cancels before the private
execution decision; after that decision, completion can race cancellation.
Closing the authority generation reaps its worker before removing the runtime
key. Startup removes old releases before opening input or accepting clients.

Firstboot never releases a key, including for legacy TPM-only stores. It
isolates ownership before application-home provisioning and leaves sealed
stores locked without placeholder writes or token I/O. File and TPM-only
stores are migration inputs only: the portal refuses their credentials.
A refused ownership migration quarantines an admitted leaf as root-only;
failure before quarantine is diagnosed as unconfirmed isolation. Other
services can continue under the rules in `td-secret/DESIGN.md`.

There is no password, file-key or TPM-only fallback after token enrollment.
Old snapshots may retain prior file keys and credentials. Neither token
recovery nor the read-only status query recovers a lost TPM seed or a changed
PCR policy. The TPM device stays root-owned; the portal receives only the
volatile release, and applications receive only their credential bytes.
`td-secret/DESIGN.md` specifies the memory, physical-bus, rollback and update
boundaries and the separate td-vtpm oracles.

The secure-attention prerequisites reserve distinct compositor, broker
and portal identities in immutable `/etc/td-principals.tsv`; application
identities are the workload account ledger's rows, and the image's table
holds none. Firstboot checks those reservations against
all account databases and persists their union in
`/var/lib/td/principals.tsv`, retaining retired assignments so updates
cannot reuse their UIDs. The image consumes the compositor assignment at
UID/GID 993, broker assignment at UID/GID 992, and portal assignment at
UID/GID 991. The application accounts, private state, cgroups, socket
authorization and fetch services consume their assignments atomically.
`td-authd/DESIGN.md` specifies the canonical table, account classes, and
durable ledger. The root-configured `td-authd application-start`
prerequisite can consume an activated application account through
td-login and requires its assigned cgroup before executing the fixed
application command. It has no public request endpoint. Stock
application units consume those accounts and require successful firstboot.
Foreign grant-bearing units also require successful root filesystem
preparation.

The paired compositor's physical attention screen selects enrollment and
unlock operations. Secret operations require a complete,
immutable prompt confirmed presented before token acquisition; a queued
frame is not a presentation receipt. Bind the FIDO2 challenge to a fresh
nonce and a domain-separated, versioned, length-prefixed encoding of the
requester, operation and descriptor-pinned arguments. td-owned workers
serialize their requests. Firefox can independently solicit a touch from
a shared key as described in "Using a website passkey in Firefox".
Possession plus user presence is the requested secret-store
policy: a token left available to a walk-up attacker remains usable by
that attacker. This is distinct from the hardware PIN disk/session policy
in `td-install/ENCRYPTION.md`.

The `native-secret-system` integration step boots a test-only system
variant through signed selection and verified kexec, using stock firstboot,
service supervision and jailed mail for enrollment, credential replacement,
cold second-token recovery and relocking. The test selector also
measures the verified deployment and exact boot arguments in PCR 11; the
second kernel independently verifies that value. Enrollment still uses
synthetic PCR 7, and authenticated firmware entry and update-safe
release are not yet provided. The synthetic extension and UHID devices
remain absent from the shipping system; see `td-secret/DESIGN.md` for
the exact proof and limits. Its second sequence stops td-vmm with a
submitted write awaiting consent and after an acknowledged replacement,
then requires cold locked startup, no ready request, fresh recovery
consent and the correct old/new credential. The first cut follows the
authority admission receipt; the public client prints attention
instructions only after root validates the queued request. The host
backing storage and TPM emulator stay alive; this is guest-crash
evidence at those boundaries, not a host-power-loss or torn-sector
model.

The store, TPM protector, FIDO2 enrollment/release and typed one-operation
writer are connected. The stock direct-kernel VM remains unenrolled;
software and emulator checks do not certify a physical platform's PCR
measurement chain or token timing. No path adds a remote server,
synchronization service or password fallback. `td-secret/DESIGN.md`
specifies the exact format, boundaries and verification limits.

## The mail and text editor

**Shape.** A dependency-free Rust crate, `td-editor`, built as a static
target recipe from the checkout with `td-ui` and `td-compositor` staged
beside it (the td-taskmgr shape, since it links the toolkit as a second
crate). It is a native Wayland client. td-editor is a shipped recipe and
a library crate, and the system image links it at `/bin/td-editor` as a
system-tree program run from the terminal, like td-photo; the `$EDITOR`
contract in `td-editor/DESIGN.md` stands for callers outside this tree.
td-mail runs no editor child: it composes in the document view embedded
in its own window ("Composing in place" under
`applications/updates.md#td-mail-and-td-news`), so the `mail` package
ships no `/app/bin/td-editor` and sets no `EDITOR`.

**Rendering.** Section 3 of `td-term/DESIGN.md` pins a Unifont PSF2
face and a pure renderer over it; td-term draws with it, and in td-ui's
pinned outline face fitted to its cells where the image has it. The
editor borrows the face exactly: the PSF2 reader and pinned face are
shared source the compositor embeds and `td-ui`, the shared UI toolkit
(`td-ui/DESIGN.md`), mounts once for every program that depends on it by
path (the way `engine/src/permissions.rs` is shared with td-jail), and
paints with td-ui's raster, so every td-ui consumer renders the same
cells with one painter. The one face besides Unifont is td-ui's pinned
outline face, fitted to those cells for live windows (td-ui/DESIGN.md,
"The grid fit"); the compositor keeps its own painters over the bitmap
face (the attention sheet among them), the terminal's cell renderer is
td-ui's `vt_render`, over both faces, and td-ui's raster is the one
every other toolkit consumer shares.

**Behaviour.** (1) A buffer model and an Emacs keymap as pure data with
tests: movement (`C-a`, `C-e`, `C-f`, `C-b`, `M-f`, `M-b`, `C-n`, `C-p`,
`C-v`, `M-v`), mark and region (`C-SPC`, `C-w`, `M-w`, `C-y`), kill
line (`C-k`), undo (`C-/`), incremental search (`C-s`, `C-r`), save and
quit (`C-x C-s`, `C-x C-c`), and `M-q` fill-paragraph. (2) The Wayland
client: toplevel, keyboard with the compositor's keymap, frame
submission through the shared renderer, and the resize contract td-term
meets. (3) auto-fill-mode: wrapping at a configured column while
typing, on by default for a mail draft. (4) flyspell-mode: a pinned,
reviewed word list (a source pin like every other input) and the
underline rendition on misspelled words, with `M-$` correction. (5)
Mouse selection through `wl_pointer`, and the clipboard through
`wl_data_device`, which td-compositor serves to td-term.

**Non-goals.** Syntax highlighting, multiple windows, a terminal mode.
The terminal fallback for a headless session is a later increment.

## Opening links and attachments

**Diagnosis.** `td-news` and `td-mail` open links, from a link list,
a key or a Control-press on one, through td-ui's opener
(td-ui/DESIGN.md, "Following links"): the configured browser command,
else `$BROWSER`, else `xdg-open`, run directly without a shell;
td-news's HTML digest goes the same way as a `file://` URL
(`open::file`). td-mail opens saved attachments through `$OPENER` or
`xdg-open`. The `mail` and `news` packages are static binaries on the
data-only `static-runtime`, so `PATH=/app/bin:/usr/bin` holds only the
packaged programs: there is no `sh`, no `xdg-open`, and the host's
Firefox launcher is a path the jail does not see. Outside the jail the
image has no `xdg-open` either. The portal is the designed answer
(`applications/portals.md`, OpenURI): `.OpenURI` hands `http` and `https`
to the browser and refuses `file`.

**How they open.** (1) td-portal serves
`org.freedesktop.portal.OpenURI.OpenURI` for `http` and `https` as
`applications/portals.md`'s OpenURI row specifies. The uid-991 portal cannot
launch Firefox (only Firefox's assigned UID can, through root's
`td-authd application-start`), and a second jail per click would only
forward the URL anyway, so the portal calls the running Firefox's
remote-control `OpenURL` itself, after the broker authenticates the
holder, and the `applications/packages.md#what-a-package-is` suffix
grant lets Firefox hold that profile-suffixed name. (2) `td-open LINK`
is a td-owned static program, dependency-free Rust that mounts td-busd's
message codec and client opening (and td-secret's descriptor module),
built by its own recipe and copied with its debug companion into the
`mail`, `news` and `web` closures at `/app/bin/td-open`. Mail and News set
`BROWSER=/app/bin/td-open`. Web uses the fixed path only on a person's
menu action (td-web/DESIGN.md §7). A `web` entry of a person's own in the
launcher runs the web package's copy outside the jail, as the person
(td-term/DESIGN.md, "Own launcher entries"). The program authenticates to
the session bus as its caller's UID, calls `OpenURI` with its own
`handle_token`, waits up to 200 seconds for that Request's `Response`, the
portal's bound on a file whose handler the person picks on the open-with
card (`applications/portals.md`, OpenURI), and exits 0 only for response 0.
The web package's two executables share a private mode.
With `TD_WEB_FIREFOX_HANDOFF` set, the helper accepts only an explicit
`--with firefox` and one HTTP or HTTPS link. It runs the same 35-second
portal request as the host browser. Only this paired invocation uses a
distinct nonzero status for a timeout. For a browser that is not running
every invocation has one, 3, but the portal says so only to a caller
outside every jail and, of Firefox, to td-web. Every other failure is 1.
`td-open --with firefox|web|pdf` also sets the request's
`td.handler` option, so a caller may ask for td-web link by link
(`applications/portals.md`, OpenURI); `--with web` with a file is
refused before any request, since td-web opens no file, and so is
`--with pdf` with a link: `td-open --with pdf FILE` asks for td-pdf-view
alone on the portal's card, the file's PDF signature still required. A
`td-mux://` link goes to `OpenURI` too, for the person to say on a card
whether to open that session. The mail
manifest also sets `OTHER_BROWSER=/app/bin/td-open --with web`, the
browser td-mail opens a page's link in with Shift held, so Return opens
it in Firefox and Shift+Return in td-web unless td-mail's `browser` and
`other_browser` say otherwise. The applications carry no D-Bus code, and
neither needs a bus name: a portal call is the default grant. td-ui's
opener discards the helper's stderr and reports only that it started, so
a link that does not open is diagnosed from the portal's
`TD-PORTAL-OPEN-URI` journal line, which names the caller, scheme,
response and outcome. A browser command in an application's own
configuration still takes precedence over `$BROWSER`. (3) Attachments:
saving goes to the writable `Downloads` grant the mail manifest carries,
which is the directory Firefox already shares. Opening an attachment, or
td-news's digest, needs `OpenURI.OpenFile`. The portal side
(`applications/portals.md`, OpenURI) is a copy rather than a grant: the
descriptor's bytes go into a directory only the portal writes and only
Firefox reads, so no application gains a filesystem grant and Firefox
never opens a path an application can still change. On the helper side,
`td-open` takes an absolute path or a local `file://` URL (empty or
`localhost` authority, percent-decoded) besides a link, opens the file
read-only in the application's own view, requires a regular file,
negotiates descriptor passing with the bus and sends `OpenFile("", h 0,
{handle_token})` with that one descriptor (`unsafe/td-open.md`). The
mail manifest also names it as `$OPENER`, which td-mail runs with a
saved attachment's path; td-news's digest reaches it as the `file://`
URL td-ui's opener passes to `$BROWSER`. (4) The two crates prefer
`$BROWSER` when set before probing `xdg-open`, through td-ui's opener,
so the manifest environment is enough and no `sh -c` is involved: a link
from td-news or td-mail opens in the running Firefox, and td-mail's
attachments and td-news's digest open there as read-only copies.

## Relaunching a shipped application

Mail and news launcher cards ask root to start their declared td-svc units,
which execute `td-authd application-start` as described in
`applications/privilege-separation.md`. There are no `/bin/mail` or
`/bin/news` shell entry points. Windows are independent of a terminal
and close when their application exits. The units retain
`restart=never`; a failed client is not restarted automatically. The
launcher can start it again after it exits.

An ordinary boot opens neither window. The units and workspace switches
around them name `/run/td-applications-on-demand`; only an oracle starts
them at boot to collect its evidence. Logs belong to the application
accounts, under `/var/lib/td/applications/65537/.td/app/mail/state/td-mail/`
and `/var/lib/td/applications/65538/.td/app/news/cache/td-news/`.
Configuration remains editable in the human's `.config/td-mail` and
`.config/td-news`, exposed only through the matching explicit grant.

## td-mail and td-news

**Decision.** `td-mail` and `td-news` are root crates that
DEVELOPMENT.md's discovery rule gates as dependency-free, linked static
and shipped through the `mail` and `news` packages, units and
provisioning; both trees are declaration-pinned by
`seed/local-source-roster.txt` and re-derived live from the checkout.

**Std only is the condition, not the aim.** The gate asserts every
`td-*` root crate's lock dependency-free (`builder/src/crate_policy.rs`).

**What each becomes.** HTTPS: the fetch service below. JSON: a copy of
the engine's `json.rs`, which parses and serializes. TOML: a parser for
the flat subset the two configurations use. HTML: one td-owned renderer
both crates carry, block elements to lines, links as their text and URL,
entities decoded, tables and nested lists rendered plainly; that is the
one quality trade, and it can grow. Dates: a civil-date formatter over
`SystemTime`, with no zone data, which is what the jail shows now in
effect. Cache: files under the cache directory, one per item keyed by
hash, and one state file, in place of `redb`. Patterns: td-txt's engine
where td-mail's rules take user-written expressions, so that
configuration contract does not narrow. Base64 by hand; `tempfile`
replaced by a unique name under the std temporary directory.

**The fetch service.** The one thing std cannot do is TLS. AGENTS.md
principle 2 lets td write the primitives under it (`td-primitives`); the
protocol engine stays rustls's for now, as a choice rather than a rule.
td-net is one of the control-plane programs td rebuilds as target
recipes (`TRUST.md`, "Control plane"), and the td-net tier is
the one tier with an external closure; it already carries a bounded
HTTPS client, `net/src/http.rs` over td-net's own transport (td-h1,
td-h2, td-url, rustls over `td-primitives`, webpki-roots), plus
td-inflate for content decoding. So:

1. `td-fetchd`, an applet of the td-net multicall, built as a target
   recipe through the Cargo runner from the checkout's `net/` and the
   sibling trees its recipe stages (`recipes/src/recipes/td-net.rs`)
   and the committed lock's vendor closure: the
   first target-built control-plane program, and the one target network
   client. The human `[fetchd]` remains at `/run/user/1000/td-fetch/socket`.
   Mail and news have `[mail-fetch]` and `[news-fetch]` at
   `/run/user/65537/td-fetch/socket` and `/run/user/65538/td-fetch/socket`.
   Each runs as its application's account; its directory is mode 0700
   and socket mode 0600. The application requires that service and takes
   only its own runtime's socket. The jail mounts the directory, so
   reconnection after a restart reaches the new socket. These daemons run
   on every boot after firstboot, beside their jails in the account's
   session cgroup; the jail's resource cap does not count its fetch daemon.
   They share no credentials or connections with the human service, the
   portal, each other or `web`'s `[web-fetch]` (td-web/DESIGN.md §3),
   which serves twelve counted requests at once (`--workers 12`, item 3).
   Eight subresources, including stopped ones, leave four workers
   for handoff to the separate stream pool. A page's pictures take
   at most six of the eight subresource
   fetches, sheets' included in the count, so the next page's sheets
   keep two (td-web/DESIGN.md §10, "Slots").
2. The grant is `sockets=fetch`, beside `sockets=wayland`.
   `applications/jail.md`'s mount plan step 12 binds the `td-fetch`
   directory into the jail's runtime directory when it is granted,
   read-only like the bus and as a directory like Pulse's runtime, so
   the socket a restarted service makes is the one a running jail
   connects to; the stage-2 readback's name roster admits it and
   requires the socket under it; no environment variable is added, the
   path under `XDG_RUNTIME_DIR` being the contract. `mail` and `news`
   take the grant and not `shared=network`, so their jails get the
   isolated namespace with loopback alone and the resolver is not bound.
   The CA bundle still is: td-jail binds it into every jail's
   `/etc/ssl/certs`, where a jail without the network has nothing to
   verify with it; unbinding it from such jails is a td-jail change for
   a later landing. Firefox keeps `shared=network`; it has its own TLS.
3. One request per Unix connection, a text header block and then the body.
   For a single Realtime transcription, `TRANSCRIBE` requires a stream,
   zero redirects, HTTPS, the path suffix `/realtime?intent=transcription`
   and only a bearer authorization header. Send a model ID of up to 128
   ASCII letters, digits, slashes, underscores, hyphens and dots, LF and
   4,800 to 2,880,000 bytes of whole 24 kHz S16LE mono PCM samples. The
   stream worker uses the normal resolver and TLS transport, with a
   dedicated RFC 6455 handshake and no connection reuse. Only the worker
   constructs the transcription session, append and commit messages.
   Return one complete UTF-8 event per chunk, at most 64 KiB per event,
   1 MiB in all, 2176 events, 128 frames per event. The client drops
   the stream on completion. The stream's worker and memory limits
   apply. Each origin read or write waits at most 12 seconds.

   The client writes `td-fetch 1`, `method GET`, `POST`, `TRANSCRIBE`
   or a script method below, `url …`, zero
   or more `header name: value` lines with the name in lower case and
   the spaces and tabs around the value not part of it, as in HTTP,
   `limit N` for the most response bytes it will take, `redirects N`
   for the most redirects it will have followed for it, `body N`, a
   blank line, and N bytes. The service replies `td-fetch 1`,
   `status 200`, `header` lines, `body N`, a blank line and N bytes, or
   `td-fetch 1`, `error reason`, a blank line. The ordinary limits
   are 8 KiB per line and 64 headers per head in either direction.
   An `error` line is cut at the bound.

   Only the browser's service (`--websockets`) allows a longer HTTP
   address. With `redirects 0`, the standard roots, no Unix endpoint
   and no transcription, the `url` and the first `location` value in
   the final response head can each hold 64 KiB before line framing.
   Any further Location must fit the ordinary limits and stays visible
   for redirect checks. The origin worker gets the same allowance for
   a stream with those same restrictions. The browser judges each hop.
   Under these conditions one `cookie` request field may carry a value
   up to 48 KiB. Repeated Cookie lines must all fit the ordinary limit.

   These browser replies take up to 256 KiB of HTTP/1 head bytes or
   HTTP/2 decoded list bytes, including Location, with at most 256
   regular fields. A field can use the remaining head space, subject
   to the Location limits above. Both the relay and the client bound
   the sum of name and value bytes again, excluding local framing.
   The browser supplies scratch from its budget for each long line.
   Refuse a reply if an enforcing policy cannot be relayed as UTF-8.
   WebSocket upgrades and other services keep their existing bounds.
   The browser allowance is part of both connection pool keys.

   The service refuses any scheme but
   `http` and `https`; a host that names, or resolves to, a loopback,
   unspecified, link-local, broadcast or multicast address, the
   v4-mapped and v4-compatible v6 forms and all of 0.0.0.0/8 included,
   since td's own loopback listeners are inside the shared stack and
   the grant must not reach them; a request body over 32 MiB that is not
   `bulk` (below); a
   response over the client's limit or, not `bulk`, 64 MiB; a response
   header over
   the line bound; and `redirects` over five, whatever the method. A
   `POST` asking for one to five is malformed: a redirected body is a
   different request. Script methods `HEAD`, `PUT`, `DELETE`, `PATCH` and
   `OPTIONS` require counted `public` HTTPS requests with an explicit
   deadline and `redirects 0`. The application must handle every hop.
   `HEAD` takes no body and returns just the response head, retaining
   representation metadata even for compressed content. The other
   methods follow the same body limits as `POST`. All other methods
   are malformed. A future extension for a request without `public`
   would add a reply line naming the address
   it reached and whether a `public` request would have been refused
   it, with a request key asking that a request reach only a named
   address, so td-web can keep a page's local-network reach without a
   rebound name carrying it elsewhere. The
   service speaks HTTP through td-net's own
   transport (`net/src/transport`): td-url reads the URL, up to the
   line bound, and every redirect target, td-h1 writes each request
   head and frames each response over HTTP/1.1, td-h2 frames HTTP/2,
   and rustls carries TLS. A counted `https` request offers `h2` and
   `http/1.1` by ALPN, with the same TLS configuration, versions and
   roots otherwise, and goes over HTTP/2 where the origin chooses `h2`
   and over HTTP/1.1 on the same connection where it does not; plain
   `http`, granted Unix sockets and streamed requests speak HTTP/1.1
   alone, and there is no HTTP/3 (`net/HTTP2.md`). The address
   policy is that transport's resolver: the transport asks it, with the
   host and port td-url read (an absolute name's trailing dot kept, so
   `build.` is looked up as written and is another origin than
   `build`), for every connection it makes, the first
   hop's and every redirect's, and connects only to the addresses it
   judged and returned; a URL td-url refuses is refused before anything
   is looked up, as a transport error. The error names the URL only
   if it fits the ordinary request line. It follows at
   most five redirects for `GET`, as many as asked when fewer, and none
   for other methods. Beyond a count of one or more is a transport error,
   beyond none the `3xx` itself, and a redirect with several `location`
   fields, one from https to plain http, or one to another scheme is
   refused. It drops `authorization` and `cookie` on the way, so a
   client that carries a credential across a redirect asks for none, is
   handed the `3xx` with its `location`, and follows it itself, a
   relative one joined against the URL it asked for; it sends
   `user-agent: td-fetchd/1` and `accept: */*` unless the client names
   them, only the last value of a header the client names twice, and
   `Accept-Encoding: gzip, deflate` for counted requests and browser
   navigation streams (below). A `POST` whose
   headers ask `Expect: 100-continue` and whose body is not empty has its
   head sent alone; its body follows the origin's `100`, or a second's
   silence (an HTTP/1.0 origin sends no `100`), and a final answer before
   either is the reply, the body never sent and the connection not kept.
   td-inflate
   decodes gzip (including concatenated members) and zlib-framed deflate;
   raw deflate, unknown or stacked encodings, corrupt streams and trailing
   data are refused. Counted requests cap the client's limit at 64 MiB
   and bound decoded bytes before each expansion. Their compressed input
   has its own 64 MiB cap. Decoded replies omit `content-encoding` and
   the wire `content-length`, with `body N` naming the decoded length for
   counted replies. Bodyless 204/304 responses keep their metadata without
   decoding. Streams other than navigations request identity and refuse
   unsolicited compressed responses before sending a body.
   This is the same in-tree inflater used for source archives and PNG,
   with no new external dependency. The reply relays each response
   header name once, in the order first sent, with its values in order;
   a non-UTF-8 value on `content-encoding`, `location` or a CORS
   grant (`access-control-allow-origin`, `access-control-allow-methods`,
   `access-control-allow-headers` or `access-control-expose-headers`)
   refuses the response. Other
   non-UTF-8 values are dropped. The service gives the whole
   exchange with the origin, redirects included, five minutes over
   `http.rs`'s connect deadline (30 s for the connect and TLS handshake
   together, within it): the transport's whole-exchange deadline, which
   starts when the exchange is called and arms every raw read and write
   on the socket with what is left of it, the TLS handshake's and those
   inside one TLS record included, so an origin dripping bytes cannot
   hold one read past it. A bounded number of
   connections are served at once, four, or as many as a unit's
   `--workers N` names, at most sixteen; the rest wait.

   A counted request may carry `deadline N`, N milliseconds from 1 to
   300,000, which gives its exchange with the origin, redirects included,
   N in place of the five minutes, by the same whole-exchange deadline;
   only a public `https` streaming GET with `redirects 0` may also
   carry this line, reducing the relay's total below.
   The name lookup stays outside it, the recorded gap below. td-web asks
   it of each subresource hop: for a sheet, what is left of its page's
   wait for its sheets, so a sheet no one will apply holds no worker past
   it; for an inline picture, what is left of its own 30 s
   (`PICTURE_WAIT`) from when it was asked, so a picture whose origin
   never answers holds its worker and slot at most that long. An older
   service refuses the unknown line.

   A counted, non-public request may carry `tls-ca N`, where N is 1 to
   65536, with `redirects 0`. After the blank line it sends N bytes of
   PEM CA certificates, then the declared request body. The service uses
   only those roots for this HTTPS request, with ordinary signature,
   expiration and hostname verification. Empty, invalid or oversized
   bundles fail; HTTP, streaming, public-policy and automatic-redirect
   combinations are refused. The service never reads a caller-named
   certificate path or changes global roots. Reused HTTPS agents are scoped
   to the exact CA bytes (or the public-root choice), address policy, redirect
   limit and whole-exchange budget. An older service refuses the unknown
   field, without fallback.
   td-mail's optional per-account `tls_ca_file` is an absolute path read
   at account connection, bounded to the same size. It supplies these
   bytes only for the origin of the configured `well_known_url`; other
   origins use public roots. The file must be visible to the application
   in its jail. This changes TLS trust, never the destination policy.

   An explicitly configured host service may grant at most 64 canonical
   absolute Unix socket paths with repeated `--allow-unix PATH`. A counted
   request selects one exact path with `unix-socket PATH`, `redirects 0`,
   no `tls-ca`, and the fixed logical origin `http://localhost`, as
   td-url reads it (so `http://localhost:80` names it too; any other
   host, port or scheme is refused). Public, streamed and
   automatic-redirect combinations are refused. The request goes
   through the transport's Unix connector, which performs no DNS lookup
   and has no TCP fallback. Before each request, and before and after
   each connect, the socket is checked: same-UID mode 0600 in a mode-0700
   directory, with physical root/current-UID ancestors (writable
   ancestors must be sticky). Root and same-UID namespace writers are
   trusted. Connecting is held to the connect budget through td-fs's
   bounded connector; every raw read and write on the socket is armed
   from the exchange's deadline, on a kept connection as on a new one.
   The exact socket path is part of the pool key. Image fetch services
   grant no paths by default.

   Counted, non-public HTTPS or granted Unix requests can reuse a
   connection when GET explicitly requests zero redirects, or POST
   carries a nonempty body. Every exchange supplies fresh headers and
   credentials. Each agent, a transport client keeping at most one idle
   connection, is exclusively checked out until its bounded response is
   fully consumed; errors or incomplete bodies discard it. A service
   retains at most four idle agents beside its active workers. Checkout
   and return retire agents after four idle seconds, sixty seconds of
   lifetime or sixteen completed exchanges; there is no background idle
   reaper. Within an agent, the transport keeps a connection only when
   the response's body was read to the end td-h1 framed it, with
   nothing read past it, and td-h1 says it may be reused (HTTP/1.1, no
   `connection: close`, a delimited body); it reuses one only for the
   same origin (scheme, host and port, or the Unix socket), and only
   after a look at it that does not wait finds nothing from the peer, no
   close and no octet out of turn, complete TLS records already taken
   included (the octets of a record not yet complete are not seen).
   A reused connection asks the resolver nothing: the address policy was
   applied when it was connected, for the same origin. Network HTTP,
   automatic redirects, empty POST, public-policy and streamed requests
   do not reuse HTTP/1.1 connections, and those exchanges send
   `connection: close`. Over HTTP/1.1 the transport never sends a
   request again: one that fails on a kept connection fails, an empty
   mutation stays off one regardless, and a nonempty POST is not
   replayed after its body is sent.

   HTTP/2 connections are the service's, shared by every counted
   `https` request whose origin chose `h2`, its redirect hops included:
   one connection carries up to sixteen requests to one origin at once,
   each in its own stream, and is kept for the next under that origin
   and the request's kind. A `public` request shares a connection only
   with `public` requests to the same origin, whose addresses passed the
   egress relay's predicate when the connection was made; an account
   request only with account requests naming the same roots, its own
   `tls-ca` bundle byte for byte or the public ones; never one kind with
   the other. A connection takes no new request once it is 60 s old,
   after a GOAWAY, once it has stalled (3 s with nothing read from the
   server while a request on it waits on the server alone, or did when
   it went, or a write to it is held), or while the server allows it no
   more streams; the service keeps eight, each closing after 4 s
   carrying nothing. Empty
   `POST`s and automatic redirects' `GET`s, which stay off kept
   HTTP/1.1 connections, share HTTP/2 ones too: HTTP/2 says what the
   server did not process, by GOAWAY's last stream and REFUSED_STREAM,
   so a request on a connection the server was closing is sent again
   rather than lost or sent twice. A
   request on one keeps its worker and its whole-exchange deadline as
   over HTTP/1.1: it never waits past the deadline (a response whose
   body stops after its head lasts to it, as over HTTP/1.1), and its
   stream is reset when it stops waiting, so the connection goes on for
   the others. A request the server says it did not process (a GOAWAY
   naming an earlier stream, or REFUSED_STREAM before the head) is sent
   once more on a new connection, the body held whole with it; nothing
   is sent again otherwise. `net/HTTP2.md` gives the threads, the bounds
   and what one connection holds.

   Public roots are webpki-roots' store, from the package td-net pins
   exactly, over rustls with td's own provider, `td-tls-provider`, and
   TLS 1.2/1.3; each agent builds its rustls configuration once, so
   session resumption is scoped to one agent, and offers `h2` through a
   copy of it differing only in ALPN, which rustls's core carries, so
   the crypto admission (`builder/src/crypto_policy.rs`) is unchanged.
   Custom roots replace
   public roots, each first held to rustls's trust-anchor parse, so a
   bundle with a root rustls cannot parse is refused whole. Streaming
   retains its separate process and idle-deadline policy below.
   Blocking DNS remains the recorded gap: the address-policy resolver
   looks a name up through a blocking call outside every deadline, and
   once it returns the exchange is held to what is left of its deadline.

   A request may carry a `stream` line, with no value; without it the
   above is the whole protocol, unchanged. With it, the reply head ends
   in `stream` where it would say `body N`, and the body follows as
   frames, each `chunk N`, a line, and then N bytes, N from 1 to 64 KiB,
   written as soon as the origin's bytes are read; the stream closes with
   an `end` line, or with an `error kind: reason` line, cut at the line
   bound, when the origin breaks off mid-body, a bound is passed or the
   limit is crossed. A refusal or a failure before the origin's head is
   the same `error` head a counted request gets. Every rule above holds
   for a streamed request: the scheme and address policy, the line,
   header and body bounds, the redirect and `POST` rules and the response
   limit, which bounds the sum of the frames after decoding.
   The frame that would cross it is not sent, and the stream ends `error
   refused: response over N bytes`.

   The stream transport has only idle bounds, so an
   origin can keep one going as long as it likes, a byte within each
   bound at a time, and a blocking read is not interrupted from outside.
   The transport caps a response head at 64 KiB (256 KiB for the
   browser) and a chunk-size line at 4 KiB. The memory bound below
   is independent of those limits. So a
   streamed request's exchange with its origin
   runs in a process of its own, `td-fetchd origin`, the same binary
   started again under that name, which reads the request on its stdin
   and writes the
   streamed reply on its stdout for the service to relay frame by frame.
   The five minutes are replaced by three bounds. An idle deadline of
   two minutes is on every read and write against the origin, the
   handshake, the head and every redirect included: the transport arms
   the socket's own timeouts with it before each raw read and write, and
   the process keeps no connection for reuse and makes each redirect's
   connection afresh. A total of
   thirty minutes is kept by the relay, which waits
   on the process in slices of a quarter second and kills it at the
   total whatever it is waiting on; writing the head or a frame to the
   client is held to the total too, so a client that stops reading
   cannot keep the process past it: a write still waiting at the total
   ends the connection, and any last line is written once the process is
   gone. A memory bound of 64 MiB, the request body's cap and room for
   the binary, TLS and the frames, is kept by the process itself, which
   reads its own resident and swapped size every 10 ms and ends with a
   status of its own past it, or as a failure if it cannot read it; the
   relay ends the stream `error refused` naming the bound, and what the
   process can hold is the bound and what it takes in within one look.
   Two minutes is twice `http.rs`'s stall bound because a model's first
   token after a long prompt, or reasoning it does not stream, can be a
   minute of silence from a provider that sends no comment to fill it;
   thirty minutes is six times the counted budget, tens of thousands of
   tokens at a slow provider's rate, and still an end to an origin that
   keeps a stream alive a byte at a time. A public single-hop HTTPS
   GET can shorten this total with a deadline. Closing the connection
   also interrupts a stream. A client
   says nothing after its request, so between slices the relay reads its
   connection, and a close, even of its writing half only, or a byte out
   of turn ends the stream and kills the process within a quarter
   second, whether or not the origin is sending. Each frame written to
   the client has the client budget to itself, within the total, and the
   client module waits for a streamed head as long as the total and a
   minute more, and for each later frame seven minutes.

   A streamed request may also carry a `bulk` line, with no value, for a
   file whose size nobody can name beforehand: a `GET`, or a `POST` with
   its `body N`, asking for no redirects and naming no deadline; any other
   shape is malformed. What bounds a bulk exchange is each of its steps
   and not their sum: the thirty minutes and the 64 MiB do not hold, the
   client's `limit` does as it is named, and a request body has whatever
   length it was announced with. No part of the service holds such a body:
   the service passes it on in pieces of at most 64 KiB, each read from the
   client within the client budget and written to the origin's process
   before the next, and the process writes it to the origin as it comes,
   so its memory bound counts nothing for it. The origin's idle deadline
   stays, five minutes instead of two while an uploaded body is answered,
   as does the memory bound. A client that goes away, or that ends its
   body early, ends the exchange with the body incomplete, so the origin
   sees a request broken off and not a shorter one. The body is passed on
   and the reply heard on threads of their own, so an origin that answers
   without taking the body, a 413 say, is relayed: over HTTP/1.1 its
   answer is looked for each quarter second in which it takes nothing,
   and when it has closed; a 2xx that comes before the body's end waits
   until the body is through or can go no further. The client module
   looks for a reply the same way and leaves the rest of its body unsent.
   While a body waits unread the relay cannot read the client's close, so
   it writes nothing to it, a write of no bytes, which fails once the
   client is gone.

   The process dies with the service. Its pipes close when the service
   does, which ends it at its next read of the request or write of a
   frame; a read the origin keeps going would hold it, and td-net
   forbids `unsafe`, so no parent-death signal can be armed: the process
   instead checks, before it reads its request, that its parent is the
   service that named itself on its command line, and looks again every
   10 ms, ending when the service is gone. A name lookup that never
   answers is ended the same ways and by the total.

   A streamed request holds a worker only while its request is read, and
   a refused one while its one-line refusal is written: once it holds
   one of the places for streams, eight or as many as the service has
   workers, its worker's place goes back, so
   open streams do not delay counted requests, and one more streamed
   request is refused by name until one ends. A place is given back
   after its process has been killed and reaped. Each stream costs a
   process, about 3 MiB resident with two threads before it connects,
   and its exchange's TLS state, beside two threads in the service (three
   while a bulk body is on its way): one
   relays to the client, and one hands the request over, holding its
   body until the process has it, then reads the process's reply. At
   most six of a stream's frames are in the service at once: four
   waiting, one being read from the process and one being written. A
   client slow to read holds the process back rather than growing the
   service. In all, the service holds at most its workers' count of
   counted requests, four unless its unit names more. `[web-fetch]`
   names twelve. Its counted subresources can hold a compressed body
   up to the response cap. The browser's own limits apply to the
   decoded or identity body, 1 MiB for a sheet and 4 MiB for a
   picture. The service
   runs outside td-web's jail with no memory cap of its own, so a
   hostile page's eight subresources can each hold the three 64 MiB
   buffers below while decoding, 1.5 GiB at most, and a compromised
   td-web asking its own limits twelve such, 2.25 GiB; a cap on the
   unit is to come.
   While decoding, each can hold a compressed body, decoded aggregate and
   one gzip member, each bounded at 64 MiB, plus allocation capacity and
   decoder tables. There are at most eight HTTP/2 connections kept and,
   beside them, those carrying requests no kept one could take, at most
   one for each counted request in flight. Each holds about 90 KiB of
   protocol state (about 524 KiB for a browser connection), TLS's
   buffers, about 96 KiB read ahead, 32 KiB of
   plaintext and its driver's output buffer (one pass over the board,
   its control output beside it small: heads opened
   while it is below 256 KiB, so that and one head more, about 0.6 MiB
   for 63 lines of 8 KiB, one Cookie value up to 48 KiB and a browser
   address up to 64 KiB,
   and 64 KiB of each of sixteen bodies, about 2 MiB at most, let go
   after a pass that grew it past 128 KiB), and
   per request on it at most 64 KiB of its body ahead of the windows
   and 256 KiB of its
   response not yet read, with two threads. The service also holds its
   streams' request bodies, but a bulk one's,
   of up to 32 MiB with their frames; their processes hold up to
   their bound each, and what one look lets past it. The client module
   carries `get_stream` and `post_stream`, whose `Stream` hands over a
   frame at a time and holds each frame to 64 KiB, a bound a recipe test
   holds to the service's, and their sum to the limit; neither
   application calls them. `StreamRequest::Download` and `navigation_within`
   are the bulk forms for td-web's downloads and navigations. Both
   hand over frames. A navigation POST reads the upload from the
   caller's reader into the caller's buffer. Both wait seven minutes per step
   (`BULK_WAIT`) and look every tenth of a second whether the caller gave
   up.
   A navigation can turn into a save without another request. It
   therefore uses a stream from the first hop, paying for a separate
   process and foregoing connection reuse. Only the browser service
   accepts the valueless `navigation` line, only with `bulk`. Its origin
   process negotiates compression and decodes into frames using a
   16 KiB input buffer, a 32 KiB history window and one block's tables.
   The process may read 64 MiB of compressed data between frames,
   bounding work even on empty blocks. The decoded total obeys the
   client's limit. The process sends `end` only after the last checksum
   and the exact end of the encoded stream. An error after any frame
   invalidates the whole response.
   The browser stops an ordinary GET or POST hop after five minutes
   until the download offer. The service's idle bound still applies,
   two minutes for GET and five for POST. File uploads and confirmed
   saves retain the per-step bulk wait. A blocked service write to
   the browser times out after 60 seconds. The browser expires
   paused offers after 50 seconds, including in background tabs.
   An offer holds a navigation place until expiry, release or transfer
   to a save.
   The browser has up to four such workers, four download workers
   and four scripted GET slots. The service refuses a stream past
   its twelve places, including while a cancelled child is reaped.

   td-agent's model client
   (`td-agent/DESIGN.md` §5) is the first that does, streaming each
   turn through `post_stream`.

   **Secure WebSockets.** Only the browser service starts with
   `--websockets`. On the same private Unix socket this admits a
   separate request consisting of `td-websocket 1`, a line
   `url wss://host/path` and a blank line. There are no other fields.
   The service replies `td-fetch 1`, `websocket` and a blank line
   after a successful upgrade, or a normal error head. Each direction
   then carries one whole message at a time. A one-byte kind (1 for
   UTF-8 text, 2 for binary or 8 for close) and a four-byte big-endian
   count precede that many bytes. A close is empty or carries a two-byte
   big-endian status followed by at most 123 bytes of UTF-8 reason.
   The client can name 1000 or 3000 through 4999. The service returns
   the peer close only after both close frames. EOF alone means failure,
   including a failed echo of the peer close. After the handshake the
   relay drains overlapping client writes for up to two seconds to let
   the client read its terminal packet. It answers pings until the peer
   close arrives.

   The browser binds the URL to the page's HTTPS origin. The daemon
   knows the destination alone and derives the HTTP Origin from that
   exact authority. It takes only canonical URLs accepted by td-url
   with the HTTPS spelling within 2048 bytes, without user information
   or fragment. Every address must pass the public checks below, even
   under the test loopback flags. Each socket gets a new TLS connection
   with the public roots, independent of the HTTP pools. The td-h1
   WebSocket entry points send a fixed GET and require HTTP/1.1 101
   under 16 KiB and 64 fields, with the expected accept value for a
   fresh random key. No redirects, cookies, custom fields, extensions
   or subprotocols. Incoming cookies are ignored. The service validates
   unmasked RFC 6455 frames and UTF-8 after reassembly, answers pings
   and masks each outbound frame with fresh random bytes.

   Four connections per daemon have their own slots. Admission returns
   the counted worker slot before DNS. A full pool leaves all twelve
   counted workers available and holds four extra service threads,
   TLS state and sockets. Each connection charges its two fixed message
   buffers (1 MiB plus the header each) to a 2 MiB plus 4 KiB budget,
   for 8 MiB plus 16 KiB of buffer budgets in all. The daemon refuses
   a fifth connection. The opening timeout is 15 seconds, subject to
   the same blocking DNS gap as counted requests. The relay lasts at most 30
   minutes, limits a message to 4096 fragments and stops on stalled
   partial messages (30 seconds), writes (2 seconds), an unanswered
   close (5 seconds) or a disconnected client. It polls between TLS
   reads and while blocked delivering to the browser. A pending connect
   or TLS handshake may hold its slot until its deadline after a client
   disconnects.

   **OpenRouter Live.** The primary user's service on td and the
   td-agent host launcher enable `--openrouter-live`. This admits
   `td-live 1`, one `bearer TOKEN` line and a blank line. Any client
   with access to that socket can supply its own credential. The service
   has no key store. Accept only graphic ASCII starting with `sk-or-`
   within 4096 bytes. The daemon supplies the entire destination,
   `wss://openrouter.ai/api/alpha/realtime?model=openai/gpt-live-1.2`.
   Use the browser relay's public address policy, TLS, frame protocol
   and connection slots. Add one Authorization field to this upgrade
   alone. Address policy or HTTP 401, 402 or 403 yields
   `td-fetch 1` and `forbidden` followed by a blank line. Never return
   provider error bodies or follow redirects. Limit the relay to 20
   seconds from the start of the upgrade. This option grants no
   browser WebSocket access. See td-agent/DESIGN.md for the diagnostic.

   A request may carry a `public` line, with no value, for a URL that
   neither the person nor the application chose: td-agent's `web_fetch`
   (`td-agent/DESIGN.md` §12), whose model picks it, and td-web's
   subresources and redirect hops to another host, a form's POST sent
   again by a `307` or `308` among them, which a page picks
   (`td-web/DESIGN.md` §4). The browser passes `public` through
   `td-fetch-client`'s `navigation_within` on each
   such navigation hop, following redirects itself. Every address the
   resolver returns is then also judged by the egress relay's predicate
   (item 6), against this machine's own addresses and networks read
   once for the request, so a model's URL reaches no LAN host, no
   private, shared or translated address, and no listener on this
   machine's routable address, whatever it names; one refused address
   refuses the request, as in item 6. A public request that takes a
   kept HTTP/2 connection (above) is not judged again: it relies on the
   judgment made when that connection was opened, for a public request
   to the same origin under the same share key, at most 60 s before.
   That is safe because TLS binds the connection to the origin it
   authenticated, its peer address is fixed for its life, and nothing is
   looked up again, so a name rebound after the judgment never reaches
   another address over it. Without the line nothing changes:
   the grant still reaches a LAN, as `shared=network` did. An older
   service refuses the line as an unknown head key, so a client asking
   for it never gets less. The client module's `get_public` sends it
   with `redirects 0`, its caller judging each `location`;
   `post_public` likewise for counted POSTs. `get_public_within`
   also passes a `deadline`.
4. Evidence. The boot VM has no route out, so the evidence is the socket
   and the policy: `[fetch-evidence]` connects as the UI user, asks for
   an unspecified-address URL and expects the exact refusal; inside the
   jail, the stage-2 readback already requires every granted socket to
   be present and mounted read-only, so `TD-MAIL-RUNNING` under the
   grant proves the socket reached the instance; the marker
   `TD-FETCH-OK` is latched as an exact line, a kernel record on its end
   aside, and required by the oracle. Host side, the crate's own tests,
   which the `net-test` preflight runs, serve the applet against a std
   `TcpListener` on loopback under an explicit allow flag and pin the
   framing, the caps, the header rules and the redirects, a `deadline`
   given up at what it asked and `--workers` places taken; against a
   loopback HTTP/2 server written over td-h2's frames, ALPN chosen and
   declined, requests at once on one connection, an unread response
   holding back its stream alone, the retry rule both ways and its one
   retry, public and account requests kept apart, a stream past its
   deadline reset with the connection going on, a connection gone silent
   or no longer read passed over by the next request, redirects, the
   connection's age, the pool's bound, and `h2` offered on direct
   `https` alone; and, running
   the built binary as the service with test-only shortened bounds that
   only the allow flag admits, a streamed request's frames as they
   arrive, the idle deadline, the total and the memory bound each ending
   a stream and the origin's connection with it, the limit over the
   frames' sum, an origin's failure mid-body, a client's hang-up during
   the origin's silence and while a write to a client that stopped
   reading waits, such a client held to the total, open streams leaving
   the workers to counted requests and a ninth refused, and the origin
   process ending with a killed service; no recipe check builds td-net.
5. What this buys, exactly: the applications hold no socket but a unix
   one, resolve no names, perform no TLS verification, and their closures are
   std; TLS trust, timeouts and body caps live in one reviewed place,
   and a jail that lost its grant loses the network entirely rather than
   its unmounted sockets. What it does not buy: a destination policy. An
   application with the grant reaches any `http` or `https` host the
   machine can, as `shared=network` allowed, less loopback and the link;
   a LAN, and a listener on the machine's own routable address, are among
   what it reaches unless the request says `public` (item 3); and a name
   that answers the resolver one way now and
   another way later is defended only as far as the address it returned
   is the one connected to; and a name lookup is outside every deadline
   of a counted request, since the address-policy resolver looks a name
   up through a blocking call, so
   a resolver that hangs holds a worker until it answers (a streamed
   request's lookup is in its origin process, which the total ends).
   All four are recorded as gaps.
   `applications/privilege-separation.md`'s claim list gains the
   sentence: `sockets=fetch` mediates the transport, not the
   destinations.

6. **The egress relay, td-fetchd's destination-carrying sibling.**
   td-agent's workspaces reach the network only through a proxy its
   tool host serves inside the jail, whose connections td-agent judges
   against the workspace's policy and opens through `td-egressd`, an
   applet of the same `td-net` tier (td-agent/DESIGN.md §10). It is
   not a grant: no jail binds its socket, and no package's `sockets=`
   names it. The relay answers td-agent alone, at `td-egress/socket`
   under the launch's runtime directory, beside `td-fetch/socket`,
   with the same 0600 socket in a 0700 directory, the same bind and the
   same end with the launched program; `td-net launch` serves it only
   for td-agent. On td the `egressd` unit serves it as td's account at
   `/run/user/1000/td-egress/socket`, beside the fetch service's, where
   no jail binds it either. Its protocol is one request per connection, a
   `td-egress 1` line and either `probe` or `connect HOST PORT`, a host
   being an IPv4 address, an IPv6 address bare or in brackets, or a DNS
   name of letters, digits and hyphens whose last label is not a number,
   decimal or `0x` hexadecimal (the resolver would read `10.1` or
   `0x7f.1` as an address), and a port one to five digits;
   the answer is `ok` or `error malformed|refused|transport: why`. After
   `ok` the connection carries the destination's bytes both ways until
   either side ends or fails, five minutes pass with no byte moved
   either way, or an hour passes; then both connections are shut whole,
   so a protocol that half-closes one direction and goes on in the
   other is not carried. Each read and each write waits only as long as
   those deadlines allow: a destination or client that stops reading
   while nothing moves the other way is let go at the idle deadline,
   and one that stops reading while the other way keeps moving, at the
   total.

   A name is resolved once, by the relay, within ten seconds, with at
   most 32 lookups under way, those given up on included; every address
   it returns is checked, and one refused address refuses the request,
   so a name that also resolves somewhere private reaches nothing. The
   address connected to is one of those checked, all of them tried
   within thirty seconds. The predicate is its own, stricter than item
   3's. It refuses loopback, 0.0.0.0/8, link-local, broadcast,
   multicast and 240.0.0.0/4, RFC 1918, carrier-grade NAT
   (100.64.0.0/10), 192.0.0.0/24, 198.18.0.0/15 (where local proxies
   map names), the cloud platform endpoint 168.63.129.16; IPv6
   unspecified, unique-local and site-local, NAT64's local-use prefix
   whole; and the IPv4 address carried by an IPv4-mapped, SIIT,
   IPv4-compatible, NAT64 well-known-prefix, 6to4 or Teredo (server and
   client) address. It refuses this machine's own addresses and
   networks too, read on each request without `unsafe`: from
   `/proc/net/fib_trie`, every local route, an AnyIP prefix included,
   and every network routed straight to a link that holds one of them;
   from `/proc/net/if_inet6`, every address; from
   `/proc/net/ipv6_route`, every route with no next hop that holds one
   of those. A network that holds none of the machine's addresses is a
   tunnel's route to the far side, a VPN's split routes included, or a
   route to nowhere, and is not taken; nor is a prefix shorter than /8,
   or /16 for IPv6, which is a tunnel's way to everything even when it
   holds the tunnel's address. Failing to read the lists refuses the
   request.

   Of item 5's gaps, the relay closes the destination policy, which is
   td-agent's, and bounds its name lookups. It does not close the rest:
   a neighbour reached through a gateway, on a network this machine has
   no route of its own to, is reached; so is the LAN through a NAT64
   with a network-specific prefix, whose IPv4 address the relay cannot
   know; and a name is defended against rebinding only as far as the
   address connected to is one checked. The relay sees TLS as
   ciphertext, so td-agent's policy is by host name, and a host that
   fronts other domains carries them. On td the relay is served by
   the `egressd` unit (item 6).

**The trees.** The two trees are `td-mail/` and `td-news/` at the root.
Each is a std-only root crate under td's deny lints; the td-json,
td-toml, td-html, td-civil, td-kv and td-fetch-client crates carry what
both share, and both depend on them by path (AGENTS.md principle 2).
td-mail's `regex` module keeps only its rules-dialect adapter over the
td-regex crate, which td-txt includes by path. Each tree is built by a
static Cargo recipe over the tree interned as its `<crate>-source` seed,
its td sibling trees staged beside it (`local_source_trees`), with the
local-source exclusions specified in `BUILD-CACHE.md`, "Local-source
staging". Each crate's identity is declaration-pinned by
`seed/local-source-roster.txt` and re-derived live from the checkout on
every run; a change to a retained input moves no committed row (that is
the whole point — see `BUILD-CACHE.md` "Local-source staging").
Per-user state under the names `tmc` and `tn` (`~/.config/tmc`,
`~/.cache/tn`, drafts, the spam model) is abandoned rather than
migrated: there was no release, only development VMs, and td-firstboot
provisions the new directories.

**td-news and td-mail draw in td-ui windows.** Neither has a terminal
layer: each crate forbids `unsafe` outright, and no shipped application
needs the `devices=tty` grant. Each crate's recipe is `Recipe::rust`
with `td-ui` and `td-compositor` staged beside it, as td-taskmgr's is, a
static PIE; rust-userland-auto-test holds it to that shape. The `news`
package keeps `sockets=wayland;fetch`. The `[news]` and `[mail]` units
launch `direct` as Firefox is, with no `terminal` ordering, and are
ready when the compositor's layout report names the toplevel by app id
in a record anchored at its every field, so a title cannot forge one,
polled to the unit's timeout. td-mail's window opens before the account
connects, the session's one connector thread making the connection
behind it, the backend holding every command until the connection is
decided and the mailbox list loading until then, so the credential and
discovery round trips never hold the toplevel the unit's readiness waits
for and nothing is read from the cache that the connection supersedes.

**td-news shows its lists and reads an article in the document view.**
The feeds and the articles are lists, and an article is a text to read.
td-news draws in td-ui's widget window (`td-ui/DESIGN.md`, "Widget
window"): every view is an action bar whose labels are the view's keys,
a body and the status row, the body a toolkit `List` for the feeds, for
the articles under a search field and for an article's links, or the
document pane, read-only, for the article, a window of the log and the
help. The pane selects text by drag, and the arrows, Home and End are
its own chords; the reader's letters, the wheel and the page keys scroll
it and the lists by what the layout shows, so the terminal reader's
`page_size` key and its `[theme]` colours are read as unknown keys and
ignored, the window drawing in the toolkit's palette; its `scrolloff`
is read as the terminal reader read it, the rows the lists keep shown
past the selection on each side (`List::reveal_within`,
`td-ui/DESIGN.md`), so what follows the item being read stays in view.
`Ctrl-C` copies the selection to the system clipboard through the
widget window's `Clipboard` (`td-ui/DESIGN.md`, "Widget window"): the
reader captures the selection when the pane asks for a copy and offers
it while the chord is still being delivered, since the clipboard takes
a selection only at the press it answers, and the status row says
whether it was taken or why not.

**td-mail shows its mailboxes, messages and threads in lists and reads
a message in the document view.** Each view has its keys, its backend
traffic and its pending-write bookkeeping, and a scene: the window's
title, an action bar whose labels are the view's keys, a text entry
while it reads a folder name or a search, a body that is a list of rows
or a text, and the status row. The session lays the scene out in the
widget window each frame, a toolkit `List` for the mailboxes, the
messages, a thread's messages, a move-to-folder picker and a message's
links, and the read-only document pane for a message, a thread read
whole, the help and the retention and rules previews, reloaded only
when the text it shows or the pane's columns change. The list keeps its
selection in view, a press on a row is the row's key to the view, the
wheel's travel a scroll key per row, and over a text the pane's own
scroll; a view asks for the pane to move with a `Scroll` action, so the
reading keys are the pane's and the arrows, Home and End its caret's,
which selects by drag. A bar label may stand for a dropdown of the
view's keys rather than one key: the mailbox list's Folder label opens
the toolkit's context menu of its folder actions under the label, New
folder and Delete folder with their keys as shortcuts, the latter
disabled while the list has no rows, which has every key and press
while it is open (the row it activates is that key to the view; Escape
or Left, a press outside it, a focus loss or a resize dismisses it; the
wheel scrolls it where the surface shows it short) and is painted over
the frame, and which closes by itself when the view it was opened for
goes under it; the keys themselves, `+` and `d`, are the view's. HTML
is rendered to plain text. The terminal client's `scrolloff` and
`[theme]` keys are accepted and ignored; `mouse = false` still turns
the pointer off.

**Composing in place: td-mail edits a draft in td-editor's document
view.** `c`, a reply or a forward retains the draft, the `.eml` file
under the state directory with its attachment sidecar, and then opens
it in the pane, editable, its paragraphs filled as they are typed.
While the draft is edited every chord is the pane's, in td-editor's
default profile: Ctrl-S writes the pane's text over the retained file
and marks the document saved at that state; Ctrl-W pops a saved draft
and asks about an unsaved one, where `y` saves and pops, `n` pops
keeping the file as it was last saved and Escape returns to the draft;
the bar's Save and Close labels are the same requests, and while the
question is up no chord or press reaches the draft. A save is whole or
not at all: a private sibling written and renamed over the retained
file, so a failed write leaves the draft as it was and a symlink at the
path is replaced, not followed; while the composer holds a draft the
file is its own. The window's close with an unsaved draft puts the same
question instead of closing (the widget window lets its handler keep
the window on a close request, `td-ui/DESIGN.md`), so nothing typed is
lost to the close and a failed save is seen; nothing here ever deletes
a draft. A draft past the pane's ceiling is retained and not opened,
never shortened. Cut, copy and paste are a kill ring in the process, a
selection captured from any of the pane's documents, a message's
read-only view included, and pasted into the draft. The system
clipboard is the widget window's (`td-ui/DESIGN.md`, "Widget window"): a
copy or a cut is the kill ring's and then offered as the seat's
selection while the chord is still being delivered, so it is made at
the press it answers, and a held key's repeats, which have no press,
ask the clipboard nothing; a paste asks the clipboard for its text when
it offers any, which arrives whole as `Input::Paste` on a later turn
and goes into the draft it was asked for, over its selection, only
while that draft is still the one being edited (closed, under its save
question or replaced, it is dropped with a note), and is the kill
ring's otherwise; a refusal, and a paste the window reports failed or
cancelled, is the status row's note until the next key, a compositor
without a clipboard excepted, the kill ring being the whole of it then.
The `mail` package ships no editor and its manifest names none
(`applications/updates.md#the-mail-and-text-editor`); td-mail's
`[ui].editor` key is accepted and ignored, as `scrolloff` is.

**Sending: the draft goes through the JMAP server, not SMTP.** td-mail
sends the draft itself, and the transport is the one it has:
Ctrl-Enter, or the bar's Send, saves the draft and hands its path to
the backend, which reads it back (the headers to the separator, the
text, each MML `<#part>` tag as a file), matches its From to one of the
account's identities (`Identity/get`), uploads each attachment to the
session's `uploadUrl`, and in one request creates the message as a
structured `Email/set` (headers as fields, the text as a body value,
the attachments as blob ids, so the server assembles the MIME and
td-mail carries no encoder) in the Drafts mailbox and submits it with
`EmailSubmission/set`, whose `onSuccessUpdateEmail` drops `$draft` and
moves the copy to Sent (RFC 8621 §7). Every request is a `POST` through
the fetch service, so the jail's `sockets=fetch` grant is the whole of
it: no SMTP, no new port, no second credential, and a server that does
not list `urn:ietf:params:jmap:submission` for the account refuses the
send by name. While the server is answering the draft is held read-only,
so the file sent is the file retired. Sent, the draft and its sidecar
move together to `sent` beside `drafts` under the state directory and
the view closes; refused, the server's copy is removed and the draft is
the pane's again with the reason, and offline the send is refused at
once rather than queued, since the person is waiting on it. A send whose
answer never came is not repeated blind: the next send of that draft
finds the attempt on the server by its Message-ID among the submissions
and the Drafts and Sent copies made since it, and answers with it when
it went (a submission on record, or a copy no longer a draft where it
was made), or removes the copy still a draft and sends afresh. The draft
is read as the person wrote it, so what a writer puts into one is
bounded: everything a replied or forwarded message supplies below the
separator has each MML tag quoted `<#!` (as Emacs quotes yanked text),
so a message that names a file cannot have it attached on the next send,
and a decoded subject or name is kept to its one header line. The CLI's
`send_draft` is the same path. The mock server in the crate's tests
serves the session's capabilities, `Identity/get`, the upload, the
create and the submission, and the CLI test drives a draft with an
attachment through them and checks what the server received and where
the draft went.

**Attaching: a file chosen in td-ui's finder.** Ctrl-Shift-A, or the
bar's Attach, opens td-ui's shared finder (`td-ui/DESIGN.md`, "Shared
directory finder") over the draft's body, and td-mail lists each folder
itself, so what it offers is what the jail lets it read, its state
directory and the writable `Downloads` grant: no new grant and no portal call,
since the FileChooser portal grants nothing outside an existing grant
either (`applications/portals.md`, FileChooser) and td-mail carries no
D-Bus client. The chosen file is copied into the draft's attachment
sidecar by the backend, off the window's thread, read as the send reads
a part and bounded by what the connected server takes, and its `<#part>`
tag goes at the caret's line in the body, else at the draft's end, so
the send reads the copy and the copy retires with the draft, whose tags
are pointed at the sidecar's place in `sent`, a copy whose tag was taken
out removed as unsent.

**Drafts: listed from the state directory.** D on the mailbox list lists
the drafts retained under the state directory and those retired to
`sent` beside them, read by td-mail itself, so it asks no grant beyond
the state directory it already writes. A draft reopens in the pane to
edit, with its sidecar, and sends and attaches as a new one does; a sent
one shows read-only, as it was retired.

**The pane is td-ui's.** The document pane td-news reads in and td-mail
reads and composes in is the toolkit's editing core (`td-ui/DESIGN.md`,
"Editor core"), so neither depends on td-editor: each names td-ui
alone, its lock lists the crate and the toolkit, and its recipe stages
no editor tree. The td-pass notebook window embeds the same pane.

## Flathub applications

**Status: decided by the repository user.** No Flathub byte is in the
image, and where this section and an earlier one disagree about
Firefox's runtime, this one describes the code.

**Why.** An exact-commit pin assumes its URL is permanent, and Flathub's
is not: it prunes superseded commits within weeks, so every pin would
rot, for fresh installs and for every older checkout. A pin also leaves
the fastest-moving program on the machine moving at the system's
cadence
(`applications/updates.md#system-updates-and-the-applications-inside-them`).
Pinning the bytes is therefore the wrong unit for Flathub. td pins who
may sign them instead.

**What is reviewed, and what is not.** The application's *declaration*
stays in git and ships in the image: the repository
(`https://dl.flathub.org/repo`), the exact app ref
(`app/org.mozilla.firefox/x86_64/stable`), the one runtime ref it
accepts (`runtime/org.freedesktop.Platform/x86_64/25.08`), the entry,
td's permission policy, launcher presentation, environment and the
dynamic-library policy, which is keyed by application and runtime
branch, never by commit. The repository, the refs, the entry and the
runtime's td name are declared in `engine/src/flathub_app.rs`, which
td-app reads and the specs are compiled from: the repository is one
constant, `REPOSITORY`; `FLATHUB_RUNTIMES` declares each runtime's ref
and td name (`freedesktop-platform-25-08`, `freedesktop-sdk-25-08`),
which an application's manifest or a workspace spec names and, with the
application, keys its dynamic-library policy; and `FLATHUB_SOURCES`
declares each application's app ref, entry and the one declared runtime
it accepts. Flathub's signing key is compiled into td-net
(`applications/packages.md#the-firefox-deploy-tree-proof`). The payload
bytes are *not* reviewed: whatever commit the ref names when a machine
asks is admitted only if all of these hold:

1. one of its detached signatures verifies under the compiled key, with
   the `applications/packages.md#the-firefox-deploy-tree-proof`
   verifier, over the exact commit bytes;
2. `xa.ref`, `ostree.ref-binding`, `ostree.collection-binding` and
   `ostree.collection-refs-binding` name exactly the requested ref in
   `org.flathub.Stable`, so a signed commit of another application or
   branch cannot be substituted;
3. its timestamp is not older than the newest commit the store admitting
   it (the runtime store for a runtime ref, the application's cache for
   an app ref) has admitted for that ref, and an equal timestamp admits
   only the same commit, so an old signed commit cannot be replayed as an
   update;
4. the application commit's `xa.metadata` `[Application]` `runtime=`
   names exactly the accepted runtime ref, and the runtime store's
   `current` for that ref passed 1–3;
5. both graphs pass
   `applications/packages.md#the-firefox-deploy-tree-proof`'s bounds and
   both trees the deploy-tree rules and the dynamic validator: each
   graph and tree at its own store's check, and the validator over the
   application's tree and the runtime store's `current` at the
   application's.

A refused candidate leaves the current generation in place and is
reported. A new runtime branch (26.08) or a new Flathub subkey is a
reviewed change to the declaration or to `net/src/flathub.rs`; until it
lands, newer commits that need it are refused and the old generation
keeps running. Key revocation is not consulted, and a freeze attack
(serving an old but not older-than-admitted signed commit) is not
detected; the signature, not freshness, is the claim.

**Where the bytes live: the runtime store and the application account's
own home.** A runtime is stored once, in the runtime store
(WORKLOADS.md, "Runtimes"): `/var/lib/td/runtimes/<name>/`, one store
per declared runtime named by its td name
(`/var/lib/td/runtimes/freedesktop-platform-25-08/`), below the home of
the runtime account `td-runtimes`, UID 998, which only the desktop
declares. td-firstboot makes the store root `/var/lib/td/runtimes`,
owned by that account, mode 0755 (td-authd/DESIGN.md, "Application
runtime preparation"); td-app, running as that account, makes each
store, its root, `deploy/` and `generations/` mode 0755, set rather than
created so neither the umask nor an earlier run narrows them, its
`objects/`, `.work`, `lock` and state files private. Every account can
therefore read a runtime's trees, and only the runtime account can write
them: an application's account cannot write its runtime. Firefox
runs as its own account, `tda65536`, whose home is
`/var/lib/td/applications/65536`. Its cache is
`/var/lib/td/applications/65536/.td/flathub/`, owned by that account,
mode 0700, beside the jail's `.td/app` state, and holds the
application's tree alone. Neither is mounted into a jail: td-jail binds
only the application generation's `files/` at `/app` and the runtime
generation's at `/usr`, read-only. The application cache needs no
access to any human home. The cost that remains is that the
application's own tree is writable by the account the application runs
as; outside the jail only td's own launch and update processes run as
that account, and `applications/packages.md#where-packages-live`'s "not
writable by the uid that runs it" holds for the runtime but not for the
application's payload. Each has the same layout:

```text
.td/flathub/ or /var/lib/td/runtimes/<name>/
  lock                        one writer at a time
  objects/<commit>/           `applications/packages.md#the-firefox-deploy-tree-proof` object graph caches, one per commit
  objects/.<hash>.td-ostree-transaction/work/  unfinished graph for the attempted commit
  deploy/<commit>/files/      materialized trees: the application's, or the runtime's
  deploy/<commit>/size        the regular-file bytes of that tree, measured once
  generations/<n>/selection   what the generation selects
  current -> generations/<n>  what td-app ready offers
  previous -> generations/<m> the generation before it
  admitted                    newest admitted timestamp per ref (rule 3)
  checked                     time of the last completed check
  refused                     the last check that did not complete, and why
  .work/                      the ref, commit and commitmeta being checked
  .work/progress              what the writer holding `lock` is doing
```

An application's `selection` is `format=1`, `name=` the declaration,
`checks=` a SHA-256 over rule 5's inputs that no commit carries (the
entry and the dynamic-library policy), then `app=REF<TAB>COMMIT<TAB>TIME`
and `runtime=` in the same row form: the runtime store's `current` it was
validated against, whose tree is the store's. A runtime's is
`format=1`, `name=` the runtime's td name and its `runtime=` row.
The GL extension uses its own name and ref in that format and appends
`platform=` in the same row form for the Platform it was checked
against, then `validator=` with the GL validation policy version.
Advance `GL_VALIDATOR` when that policy changes. The updater reads
older generations for the floor and collection, but they cannot serve
or launch until a fresh check publishes a current version. Ordinary
runtime readers reject the extra rows. A pointer
names exactly `generations/<n>` with no leading zero. These records
are parsed by `engine/src/flathub_app.rs`, which uses no other module so
that td-jail can include it, and which compiles the runtime account's
name, UID and store root.

A generation is published by writing it completely, then replacing
`current` with one `rename(2)`; the old `current` becomes `previous`.
Only `current`, `previous` and generations a running launch or an
application's validation holds (see "What a launch holds") are retained:
after every check that passed rules 1–4 (1–3 for a runtime), other
generations, and deploys and object graphs none of them keeps, are
removed, except the commit that check tried, and so is anything else in
the store root. An application's generation keeps only its own commit:
a runtime deploy and object graph an application cache holds from
before the runtime store, when both trees lived there, go at that
cache's next update or removal, or the next revalidation that publishes.
A failed fetch keeps the private transaction for the attempted commit.
Its directory name contains the SHA-256 of the commit's hex name.
Retrying resolves and admits the ref again and rechecks every retained
object (applications/packages.md, "The Firefox deploy-tree proof").
Revalidation at launch leaves a pending download alone. Collection
after another candidate or removal drops the abandoned transaction.
A refused candidate therefore keeps its completed deploy for the next
attempt, and only the latest refused one survives. A driver refused in
staging keeps the fetched graph and may leave an empty deploy
directory. Only the presence of `files/` marks a completed deploy.
A deploy or object graph is
renamed aside before it is deleted, so an interrupted removal never
leaves a `files/` that reads as complete. A deploy of `current` found
missing is restored in place, with no new generation. A crash between
replacing `previous` and `current` leaves both naming the old
generation; that costs only the older rollback. The deploy trees follow
`applications/packages.md#the-firefox-deploy-tree-proof`'s
materialization rules, owned by the store's account rather than root,
directories 0755 and files 0755/0644 from the executable bit.

**Who fetches: `td-app`, a td-net applet.** `td-app runtime update
RUNTIME --force` runs as the runtime account and only as it, with
`HOME` exactly the store root `/var/lib/td/runtimes` and owned by it;
it resolves the runtime's ref through `refs/heads/<ref>` (a mutable
hint, never authority), applies 1–3, acquires and materializes the
commit, and publishes it in that runtime's store. `td-app update NAME
--force` runs as the application's account, never root or the runtime
account, with a `HOME` that account owns; it resolves the app ref the
same way, applies 1–3 and rule 4 against the declared runtime ref, then
takes a shared `flock` on the selection of the runtime store's
`current`, which must be the runtime account's, writable by no one
else, name the declared runtime and have a complete deploy whose
`files/` is the runtime account's and writable by no one else, and
holds it while it validates the application against that tree under
rule 5. The selection's `runtime=` row is that `current`'s. With no
runtime installed the update refuses: root's install runs the runtime's
check first (td-authd/DESIGN.md, "Application cache operation"). Every
update asks: `td-app update NAME` without `--force` is refused as a
usage error. `checked` is written only by a check that completed:
a fetch failure or a refused candidate leaves it, so td-software shows
when the application was last checked successfully. Before any tree
is fetched it reads the ref, the commit and its commitmeta and applies
1–4. Rule 3's floor is the newest row for the ref in the store's
`admitted`, `current` or `previous`, so a lost or stale `admitted` never
admits a commit older than one already selected; each store's
`admitted` keeps rows for its own ref alone. A new runtime store starts
with no floor of its own, as a fresh account's does: the runtime rows
an older application cache admitted are the application account's,
which the runtime account cannot read.
It then acquires and materializes the new commit (an existing
`deploy/<commit>/files` is complete, since it appears by one rename; a
deploy without one is cleared first), validates an application under
rule 5, writes `admitted`, and only then publishes. An unchanged check
rewrites `admitted` too. An application whose commit is unchanged but
whose runtime's `current` moved is validated again and published as a
new generation: applications always follow their runtime's `current`.
The materializer and the dynamic validator are td-engine's, which
td-app runs; td-net stays free of `unsafe`, so publication uses the
account-private lock and an absence check and plain `rename(2)` under
that lock instead of a no-replace rename. td-app reaches Flathub from
outside any jail as the account, as the mail and news fetchers reach
their servers; td has no per-uid egress filter to widen.

**What td-app answers and removes (td-software/DESIGN.md §4.2).** Four
more verbs run as the account, each refusing root, the
runtime account and a foreign `HOME` as `update` does:

- `td-app status NAME` prints one canonical record, parsed and rendered
  by `flathub_app::Status` (at most 4 KiB): `format=1`, `name=`,
  `kind=flathub`, then `current=` and `previous=` (`none`, or the
  generation and `serves` or `stale`, by `ready`'s test, each followed by
  its `.app=` and `.runtime=` rows: ref, commit, timestamp, and the
  deploy's regular-file bytes or `-` when it is incomplete, the
  runtime's measured in the runtime store), `checked=`
  (`never` or the time), `refused=` (`none`, or the time and a printable
  reason of at most 512 bytes) and `progress=`. Like `ready` it takes no
  lock and writes nothing: `progress=` is `none` unless a shared
  try-lock of `lock`, released at once, finds a writer holding it, and
  then the stage, the ref it works on (`app`, `runtime` or `-`), the
  graph's objects done, known so far and bounded, and its bytes done and
  bounded, as the writer last wrote them to `.work/progress` (`busy` and
  zeros before it has). A record a killed check left is never read as
  running, and the next writer unlinks it once it holds the lock. The
  record is written by rename and not synced, since nothing reads it
  after a crash. Each minute in which a check got further it also says so
  in one line on stderr, by which td-authd knows that a long one still
  moves. What counts is the stage and every byte or file that it fetched,
  authenticated, unpacked, synced, validated, measured or removed. One
  that waits for the lock of another operation says that, at once and
  then each minute. A check refreshes the record twice a second while it runs and
  at each stage: `resolve`, `fetch`, `materialize`, `validate`,
  `publish`, `collect`, and `revalidate`, `remove` or `delete-data` for
  the verbs below. A pointer that a concurrent check moves between its
  link and its selection is read again. A deploy's size is the one
  recorded beside it; one without a record is walked, until the next
  check records it, and reports `-` if it is collected meanwhile. A
  check that fails once it holds the lock
  writes `refused`; one that completes clears it. td-app answers only for
  a Flathub name; root synthesizes an image application's record, the
  three lines through `kind=image` (td-authd/DESIGN.md).
- `td-app remove NAME` clears `previous`, then `current`, and collects
  every generation, deploy and object graph no launch holds; a held
  generation outlives its launch until the store's next write (an
  update, revalidation or removal) collects it. It keeps
  `admitted`, so a reinstall cannot admit a commit older than one already
  admitted, and `checked`, clears `refused`, and keeps the jail state.
  An emptied `generations/` numbers again from 1. With no `current` the
  next launch refuses: the application is not installed until the owner
  installs it again in td-software.
- `td-app delete-data NAME` deletes the jail state,
  `~/.td/app/NAME`, and refuses unless `current` and `previous` are gone
  and, after a collection under the lock, no generation is left: every
  running launch holds its generation's selection (below), so a
  generation that survives is a running instance. A launch that starts
  meanwhile finds no `current` and refuses, so no instance starts on the
  state as the deletion leaves it. The
  state is renamed aside (`.removing-NAME`, finished by the next
  deletion) and then removed without following a link; it refuses,
  before the state is renamed or a mode changes, when a directory it
  can read below is another filesystem's, and checks a sealed one again
  once it is aside. With neither a cache nor state it answers that nothing
  was deleted and creates neither.
- `td-app revalidate NAME` reruns rule 5 over `current`'s application
  deploy, fetching nothing, when what it was validated against changed:
  what no commit carries (`checks=` after a system update) or the
  runtime store's `current`, which it holds as `update` does while it
  validates. It publishes the same application row under the new digest
  and that `current`'s `runtime=` row. The stale copy is no rollback:
  `previous` stays what it was, and the stale generation is collected.
  It answers as `ready` does; when the refs changed, the application's
  deploy is missing, no runtime is installed or the validator refuses,
  it answers `absent` and records the reason in `refused`. It leaves
  `checked`, since it asked no one. td-jail runs it at a launch that
  finds `current` no longer serving (below). It never waits behind a
  writer that fetches or removes: while one holds the lock it answers
  `busy` and changes nothing. It waits up to two minutes behind another
  launch's revalidation, which fetches nothing, and two seconds behind a
  writer that has not yet recorded its stage.

`ready`'s test, and so `serves`, requires the generation's `runtime=`
row to be the runtime store's `current` while that is the declared
runtime with a complete deploy: an application never runs on a runtime
it was not validated against, and follows the runtime's `current`
rather than pin an older one.

Three verbs run as the runtime account, each refusing any other UID and
any `HOME` but its own store root: `td-app runtime update RUNTIME
--force` above; `td-app runtime status RUNTIME`, the same record as
`status` parsed by `flathub_app::RuntimeStatus` with `kind=runtime`, the
runtime's td name and only `.runtime=` rows, `serves` meaning the
generation names the declared ref with a complete deploy; and `td-app
runtime remove RUNTIME`, `remove` for the store, which keeps a
generation a launch or an application's validation holds. A runtime has
no `delete-data`, `ready` or `revalidate`.

Only td-app's runtime verbs also accept the driver store name
`freedesktop-platform-25-08-gl-default`. Its update requires rules 1–3
and the signed extension metadata in `applications/hardware-rendering.md`,
"Client drivers". It holds the Platform's `current` as for an application
and validates the driver ELF graph against it on every check, including
an unchanged driver. Relative links start at the actual GL/default
mount. A fresh or restored deploy is checked in staging before its
`files/` becomes visible, even when a selection already names it.
Only after validation can the driver floor advance
or a generation be published. The driver store retains only its own
commits. A new Platform pairing publishes a new generation, even for
an unchanged driver commit. Its status uses the runtime format and
`serves` also requires the recorded Platform row to match the installed
Platform's serving `current`. A driver launch must hold a shared lock
on the driver's selection and compare the recorded Platform row with
the Platform generation held for this application. The same collection
rules protect the driver lease. The driver has no runtime roster entry.
Only Firefox's install and update request it through root. On every
machine, once the Platform and application checks succeed, root runs
`td-app runtime update freedesktop-platform-25-08-gl-default --force`
as the runtime account. Failure here leaves Firefox and its Platform
updated and returns a driver failure through the application operation.
Check now repeats all three checks. No removal through Software deletes
the separate driver store.

td-authd's `application-cache` operation is the root path to `update
--force`, `remove`, `delete-data` and `status`, selecting the account
itself from the workload account ledger, where an install first
allocates it and a removal keeps it; an application with no row there
was never installed, so its status is an empty cache's and its other
verbs refuse. Its install and update run the runtime's `runtime update`
first, as the runtime account; removing an application keeps its runtime.
An explicit runtime removal refuses while an installed application needs
it (td-authd/DESIGN.md,
"Application cache operation"). Its `runtime-cache` operation is the
root path to the runtime verbs alone ("Runtime cache operation"). td-software's
requests reach it from the compositor's control socket as private request
`24`, which root runs as a process of its own, one operation per
application at a time (td-authd/DESIGN.md, "Application requests"). That
is the only way an application is installed or updated: nothing runs
`td-app update` beside a launch, at boot or on a timer, and the oracles'
install below takes the same operation.

**When it fetches: only when the owner asks.** The repository user
decided that td-software is the only install path (td-software/DESIGN.md
§7): nothing is installed or fetched by default, at installation or at
boot, and an application updates only when the owner presses Check now
in td-software, with no background timer. A launch fetches nothing.
td-jail, launching an application whose spec names Flathub refs, first
runs `/bin/td-app ready NAME` as the account, with only `HOME` in its
environment. That takes no lock and answers with the generation
`current` names while it still serves the declaration (the `serves`
test above, `checks` included), or `absent`. On `absent` with no
`current` link in the cache, td-jail refuses: `NAME is not installed;
install it in td-software`. On `absent` with one, the declaration or
policy changed under a system update, the runtime's `current` moved, or
a deploy is damaged: td-jail runs `/bin/td-app revalidate NAME` the same
way, which fetches nothing, and launches the generation it answers; if
it answers `absent` too, td-jail refuses: `NAME did not revalidate
offline against this system and its runtime; update it in td-software`,
whose check fetches and admits again, its runtime first. If it answers
`busy`, td-jail refuses: `an update of NAME is running; launch it when
it finishes`. A launch during an update therefore never waits for it:
it runs the generation `ready` answers while that still serves, and
refuses only in the stretch where the update has moved the runtime
store's `current` and not yet published the application on it. A
machine whose account had `current` before the runtime store has no
runtime installed there, so its launch refuses until the owner updates
the application, which installs the runtime and collects the runtime
the account's cache held; one that never installed it shows it as not
installed. Host mode refuses such a spec.

**What a launch holds.** td-jail takes a shared `flock` on the
application generation's `selection` and on the runtime store's
`current` selection, and keeps both descriptors in stage 1 for the
life of the application; td-app collects only a generation whose
selection it can lock exclusively, and unlinks it under that lock; a
selection it cannot open or read, other than one absent, a link or not
a regular file, ends the collection. An application's update or
revalidation holds the runtime's `current` the same way while it
validates. So a running application's trees outlive any number of newer
generations of either, and a td-jail that locks a generation just
collected finds it unlinked and asks again (three times at most). A
workspace launch that names a runtime
(`applications/jail.md#the-workspace-kind`) holds that runtime store's
`current` the same way, with the same checks on the store, selection and
tree, and keeps it in stage 1 until the instance ends; it asks td-app
nothing, and with no `current` it is refused and names td-software as
the place to install the runtime. td-software offers every declared
runtime, including `freedesktop-sdk-25-08`
(`runtime/org.freedesktop.Sdk/x86_64/25.08`), through root's
`runtime-cache` operation. Runtimes remain after application removal
until explicitly removed. A running workspace keeps its held generation
after that removal; its next launch requires a reinstall. The held
runtime generation must be the one the application generation's
`runtime=` row names; when the runtime moved between td-app's answer and
the hold, td-jail asks again, and that `ready` answers `absent`, so the
revalidation follows the new `current`. The application tree it binds
must be a direct directory `deploy/<commit>/files` of the cache under
the account's canonical home, owned by the account and writable by no
one else; the runtime tree a direct directory `deploy/<commit>/files` of
the runtime store `/var/lib/td/runtimes/<name>`, canonical, whose
selection and tree are owned by the runtime account and writable by no
one else. Their contents are not validated again at launch. Rule 5 ran
at admission, outside a jail only td-app and td-jail run as the
application's account, and only td-app runs as the runtime account, none
of them writing a deploy it has selected. No jail sees the application
cache: `~/.td` may not be granted (the permission policy refuses it),
and td-jail reserves it at launch as it reserves the state. A jail could
not write the runtime store if it saw it: it is the runtime account's.

**How a launch is requested.** Over the compositor's existing private
channel to root td-authd (td-authd/DESIGN.md, "Fixed program launch
prerequisite"), which already pins the compositor's credentials and
process. `0d NAME` asks root to run `td-svc start NAME`, for an
application its registry holds, whose unit the image names after it.
Root keeps at most one start of each unit in flight and 16 in all, and
answers at once (`84`). On a live boot it is refused, since that session
runs only the installer. The launcher sends `0d` when an installed
application's card entry finds no window; the card lists only what
root's installed set says is installed (td-compositor/DESIGN.md, the
launcher), and the control socket's `launch` refuses one root says is
not. A second request, `0f NAME`, has root read that
unit's td-svc state, so the bar shows the launch from the card's press
until a window maps or the unit fails (td-compositor/DESIGN.md, the
strip's LAUNCH cell); it is td-svc's state, and a launch that td-jail
refuses reads as the unit failing. Starting the application's unit
grants the human nothing it could not do by asking for a terminal, so it
is not an elevation (principle 7).

**Nothing starts, installs or fetches at boot.** A link from mail or
news (`applications/portals.md`, OpenURI) therefore opens only once the
human has opened Firefox; letting the portal ask for the start would
need an authority path of its own and is later work. The deployment init
creates `/run/td-applications-on-demand` on every boot that does not
carry the autotest token, and on every live one. Firefox's unit names it
in `unless-exists=`, so an ordinary boot skips Firefox and only a launch
request starts it, and an oracle boot starts it. A physical
Super+Shift+Q on a registered application asks the supervisor to stop
the instance that owns the focused Wayland connection. An explicit stop
suppresses restart. Its `restart=on-failure` retries a launch that
failed, as one racing the session bus does, while a window the human
closed stays closed; a launch td-jail refuses as not installed fails the
same way each time, and td-svc's backoff holds it. Under the token the
oracle's applications are installed before they start, so their
readiness deadlines measure a launch rather than a download:
`firefox-fetch` runs root's `td-authd application-cache 1000 firefox
install`, the operation td-software's Install reaches, bounded at 900
seconds, names the same path, and orders Firefox after it. Then
`software-evidence`, under the same token and path and bounded at 120
seconds, drives td-software's request path as the human: `td-ctl install
firefox` on the control socket, which the compositor forwards as `24`,
then `td-ctl status firefox` until root reports that install's success
and a later record naming `current`; then root's `td-authd runtime-cache
freedesktop-platform-25-08 status` must name the runtime store's
`current`, and Firefox's cache's `deploy/` must hold exactly one commit,
its application's. Only then does it print `TD-SOFTWARE-INSTALL-OK`,
which every system boot oracle requires; it drives the control-socket
verbs td-software sends rather than td-software's window. Anywhere else
nothing installs until the owner asks. `grant-request` follows it,
before Firefox and under the same token and path, bounded at 60 seconds:
as the human it makes `~/Pictures`, asks `td-ctl grant application
firefox ro Pictures` until root answers `added` or `unchanged`, and
needs `td-ctl grants application firefox` to list it. Once Firefox is
ready, `grant-evidence`, bounded at 30 seconds, requires Firefox's
account's manifest to list that directory read-only and the view it
names to be mounted read-only and idmapped, then revokes it as the human
and needs a listing without it that keeps the seeded `Downloads` before
it prints `TD-GRANT-REQUEST-OK`, which every system boot oracle requires
(td-authd/DESIGN.md, "Grant requests"). It proves root's publication,
not td-jail's bind: nothing looks inside Firefox's jail for
`/home/td/Pictures`, so a jail that left the listed view out would pass.
td-jail's admission of manifest views is covered by its own tests and,
for `Downloads`, by the Firefox download oracle's file landing there.

**The image carries no payload.** The Firefox recipe is a declaration
alone: no source, no payload, no steps, and the version `stable`, the
branch it follows. Its package in `/td/store` keeps `manifest`, `spec`
and `exports/launcher.tsv`, and the spec names the declared refs:
`source=` the app ref, between `name=` and `runtime=`, and `runtime=`
the runtime ref rather than a store path. It is foreign without a
foreign pin (`Recipe::flathub_runtime`, the builder's rule), since it
runs bytes it does not carry. An application in the declaration table
whose recipe stages no runtime payload compiles its spec against the
declared runtime ref and carries no build-time validator, since td-app
validates it at admission; the tables step pairs it with that ref, and
the profiler's root policy names the ref and adds no image root. td-jail
resolves such a spec from the account's held generation and the runtime
store's held `current` instead of `/td/store`.

**The `claude` assignment on machines that shipped Claude Code.** A
machine enrolled while Claude Code shipped as `tda65539`, UID 65539,
keeps what a deployment cannot reach, by design: td-firstboot's ledger,
`/var/lib/td/principals.tsv`, retains the `claude` assignment, since a
retired UID is never reassigned, and seeds it into the workload account
ledger; the boot verifies only the accounts a deployment still names,
so it admits that row with no `tda65539` account anywhere, while still
refusing any passwd or group entry that claims the reserved UID or
name. Its home, `/var/lib/td/applications/65539`, with the release
binaries and runtime its cache held, stays as inert data: firstboot
prepares only the applications the deployment names, and no unit,
launcher, grant or jail opens it. Root may delete that directory; the
ledger row stays.

**A spec's trees come from one source.** Either both come from
`/td/store`, the application tree from its package (`files/`) and the
runtime from a store path, or both come from Flathub, when `runtime=`
names the declaration's Flathub runtime ref and `source=` its app ref:
the application tree from the account's held generation and the
runtime's from the runtime store's held `current`, the one that
generation was validated against. Firefox takes both from Flathub; mail
and news take both from `/td/store`. `flathub_app::spec_source` is the one rule
the spec compiler and td-jail both apply: a `/td/store` runtime carries no
`source=`; any other `runtime=` is the declaration's runtime ref beside
`source=` the declaration's app ref, and the loader policy is the one the
declaration names. A runtime ref without an app ref is refused: no
spec runs a `/td/store` application tree on a fetched runtime.

**The td-vmm oracles keep Firefox.** Most proofs of the jail, portals,
audio, input, seccomp and network run through the autostarted Firefox
(`applications/testing.md`). Under the autotest token Firefox still
starts at boot, and the install before it uses a host feed as transport,
named to the guest by a `td.feed=` token beside the autotest one (an
oracle runs no VM bridge to name it), which the deployment init writes
to `/run/td-feed` for td-app to read when no VM bridge gave one: the
integration tier's warm, `td-recipe-eval warm system-x86-64 --flathub`,
runs `td-feed export flathub`, which resolves each application's install
refs (for Firefox, the Platform, application and GL.default) against
Flathub under rules 1–2, fetches its graph, and publishes the graph, its
detached metadata and last the ref into the feed (a feed takes no file over
16 GiB, and a graph that holds one is refused before any of it is
published), and the guest
re-verifies everything, signature included, under all five rules before
admitting it. td-app asks a provisioned feed first for each ref and asks
Flathub when the feed lacks it; a ref the feed serves takes its commit,
metadata and graph from the feed alone, and a feed answer that fails a
rule is a refusal, not a reason to ask Flathub. The feed is trusted for
freshness and availability, never integrity: whoever runs it can hold a
store at any Flathub-signed commit at or above its floor, which on a
fresh store is any such commit, so a feed belongs to the host that runs
the guest. The installed-system oracle snapshots the declared refs into
a private td-vmm feed guest. Its client reaches only that peer over a
socketpair. The network oracle (`native-boot-net`) instead gets a
private `td-feed serve` of that feed on host loopback for its lifetime,
reached over td-vmm's user network, which forwards nothing inbound, as
`td.feed=http://10.0.2.2:PORT`; the boot's host ceiling and the
greeter's horizon each grow by the 900-second fetch, and the fixture
volumes by 4 GiB of cache. `./update`'s warm does not export, so a
system update needs no Flathub. The cost is that oracles need the
network at warm time, the network oracle's guest has public reach, and the
Firefox version they test floats with Flathub, which the oracle memo
does not see.

**An exception to `applications/packages.md#deliberately-not-built`.** A
bounded OSTree client (exact refs, commits, detached metadata and
`files/` objects, no summary browsing, no repository modes) and OpenPGP
verification run on the target, in td-net's `td-app`, because a machine
makes the admission decision. Following a mutable ref is not refused for
these applications; it is a hint whose answer must pass 1–5.
