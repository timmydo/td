# Everything the app expects to find

One part of `APPLICATIONS.md`, which holds the model, premises and
trust boundary and lists every part; read it first.

- **`/etc/passwd`, `/etc/group`** — synthesized per instance: `root`, the
  real uid-1000 account with a home path that agrees with `$HOME`, and
  `nobody`. No shadow file.
- **`/etc/machine-id`** — GTK and GDBus both read it. `td-firstboot`
  mints the machine's into `/var/lib/td/machine-id` once, mode 0444,
  preserved across updates like the sshd host key, and a `MUTABLE_ETC`
  entry symlinks `/etc/machine-id` at it — `td-firstboot/src/machineid.rs`
  and `provision_machine_id`, with a boot check in the image.
  **What each sandbox sees is a per-app minted value**
  (`applications/settled-questions.md`), not the machine's, so the jail
  mints one at the application-state root on first launch, validates its
  ownership, mode and 32-digit lowercase-hex shape on every launch, and
  copies that value into the instance's immutable `/etc/machine-id`: the
  host id is a cross-application linkage identifier. Initial publication
  is serialized in the private state directory and staged as a fully
  synced immutable file, so an interrupted first launch is repaired
  without accepting arbitrary invalid state. Minting is cheap, and td
  has no legacy to preserve. The broker currently returns
  `UnknownMethod` for `Peer.GetMachineId`; `applications/bus.md` must
  make that future reply use this same app value.
- **`/etc/resolv.conf`** — read-only bind of the direct regular
  `/run/resolv.conf` (td-netd's product, root's file, written through a
  descriptor root opened), only with shared network and only after td-netd has
  produced it. Naming no server with no lease, and absent before td-netd
  starts, is correct: DNS should fail like the network it names.
  **`/etc/hosts`** carries loopback and the inherited UTS hostname;
  `/etc/hostname` agrees with the same name.
- **`/etc/localtime`** — **read-only bind of the runtime's own compiled
  zone**, as required by `applications/settled-questions.md`.
  Application timezone resolution uses the runtime's data independently
  of the source-built `tzdata` recipe described in
  `td-install/INSTALLER.md`. What `applications/settled-questions.md`
  answered — *"a per-user `TZ=` reading the runtime's own zoneinfo is
  zero td code"* — is the split kept here without the environment
  variable. **td owns the NAME and the runtime owns the ZONE FILE.**
  glibc reads `/etc/localtime` when `TZ` is unset, so the bind is the
  whole mechanism: no environment entry, no per-app spec row, nothing an
  application has to be told, and `LC_ALL`-style overrides still work
  because `TZ` is left alone. The name comes from the system's
  **`/etc/timezone`** — a bounded IANA zone name, every component
  capitalised, at most three deep. The name is read from
  `/etc/timezone`, not derived from a native `/etc/localtime` symlink.
  The native system carries source-built timezone data at
  `/etc/zoneinfo`, independent of each application runtime. The system
  chooses a name, and each application's runtime supplies and validates
  its own compiled file for that name. **Unset is not a zone**, and that
  is the whole of the first case. When `/etc/timezone` is absent — or is
  the reviewed link out to state nothing has minted yet, which is the
  same "nobody has said" — there is no bind, and **the runtime is never
  asked anything**: no dependency on it shipping zoneinfo, and the
  application keeps glibc's UTC. **A named zone must be answerable**, or
  the launch is refused — including a malformed name, and including
  `UTC`, which is not special: naming it is still a choice. Refusal
  rather than a quiet fall back to UTC is the point; showing the
  operator UTC and saying nothing is the daily irritant
  `applications/settled-questions.md` named, and unset and misconfigured
  are different facts that must not look the same. The zone file is
  pinned by identity like every other bound file, and resolution FOLLOWS
  symlinks where the CA bundle's resolver refuses them — a zoneinfo tree
  is made of links, `UTC` to `Etc/UTC` and `US/Eastern` to
  `America/New_York` — so what replaces the refusal is a bound on where
  a link may LAND: the canonical target, and the zoneinfo root itself,
  stay inside the runtime. Both halves of that are checked again in
  stage 2, on the file the application will actually open — containment,
  the bound inode being the runtime's own file for the named zone, and
  `TZif` magic. A rule proved on one side of a bind only is a rule the
  readback is trusting rather than checking, and glibc reads a non-TZif
  `/etc/localtime` as UTC in silence: the failure would have no symptom
  but a wrong clock. **Host mode reads no zone at all.** Its inputs come
  from the fixture's own configuration file, so reaching for the
  developer's ambient `/etc/timezone` would break that contract and
  would refuse every empty-runtime fixture on a machine that happens to
  name a zone. A `timezone=` row at host-config `format=3` is what would
  change this. **Installation seeds the zone for applications and the
  native clock.** `td-install volume --timezone IANA-ID` validates the
  complete offline catalog before destination access and seeds
  `/var/lib/td/timezone`. The image's optional persistent
  `/etc/timezone` symlink points there; first boot leaves it untouched
  and updates retain it. No selection leaves it absent. The static mail,
  news and web packages use `static-runtime`, containing only the
  approved source-built tzdata zones and license under `files/share` and
  td-ui's pinned faces and their notices, one directory per font recipe
  under `files/etc/fonts` (`jetbrains-mono-nerd` and `noto`; TRUST.md,
  "Pinned upstream data"), with no fontconfig configuration. It has no
  executable, loader, or rendering override. Their launcher can
  therefore answer a named zone with the runtime's own file. The bar
  reads the saved name and source-built TZif rules at startup, including
  future DST recurrence, and displays the active UTC offset. Invalid
  settings show `CLOCK ?`; absence stays UTC. The bounds and session
  snapshot are specified in `td-compositor/DESIGN.md`.
- **CA bundle** — nothing here needs roots for itself
  (`applications/packages.md#the-seed-path`), but the *applications*
  still browse the web, so: **add a CA bundle as a reviewed fixed-output
  input** with provenance and SHA-256 pinned, exposed as
  `/etc/ssl/certs/ca-certificates.crt` inside sandboxes. **Which
  artifact matters and is easy to get wrong.** Mozilla does not publish
  a PEM bundle — it publishes `certdata.txt`, the NSS trust database,
  whose format is NSS's own and which carries per-certificate trust bits
  that PEM cannot express. The PEM file everything actually pins is
  **curl's `cacert.pem`**, which curl generates from that `certdata.txt`
  on a published schedule and ships with a SHA-256 beside it. So the pin
  is curl's artifact, the provenance note says "Mozilla's trust store as
  rendered by curl", and the extraction step Mozilla's own file would
  need does not exist here. PEM blocks are hand-parsed strictly; no host
  OpenSSL. Firefox brings its own NSS store regardless, and runtime NSS
  databases stay runtime-owned. The QEMU Firefox HTTPS proof is the sole
  test-only extension to the closed synthetic `/etc` roster: under the
  exact autotest kernel token, a trusted service creates one ephemeral
  CA and one exact `Certificates.Install` policy under `/run`. `td-jail`
  admits the complete root-owned mode-0444 pair or neither, and binds it
  read-only at `/etc/firefox/policies` only for the compiled Firefox
  application name. This is test-profile trust, not a shipped root or a
  general application-controlled `/etc` extension.
- **Fonts and locale** — the runtime ships fonts, fontconfig caches,
  icons and MIME data; td exposes none of its own (its PSF2 face is not
  an app font). Cache misses rebuild into the app's private
  `XDG_CACHE_HOME`; runtime cache paths are read-only. `LANG=C.UTF-8`
  by default, and a real locale only after proving the `.Locale`
  extension supplies it. `LC_ALL` is never set, so app settings can
  still override a category.
- **`.Locale` subpaths** — without them the Locale extension is hundreds
  of MB; with `subpaths=/en` it is a few. Needed in v1, because runtimes
  declare Locale as autodownload.
- **`/dev/shm` + `memfd_create`** — load-bearing for both Firefox content
  processes and every shm pool. Real writable tmpfs, allowed syscall.
- **`ld.so`** — the runtime's, through the `/lib64` symlink.
  **`builder/src/elf.rs` is never involved.** Rewriting an interpreter or
  RPATH would invalidate the authenticated artifact, mix td's libc with
  the runtime's, make extension resolution diverge from upstream, and
  create an undeclared compatibility ABI. The bootstrap's interpreter
  rewriting exists for binaries that must run against *td's* glibc; a
  runtime is a sealed world that brings its own.
- **Audio: `td-audio`'s runtime, and no device** (`applications/audio.md`).
  `sockets=pulseaudio` binds td-audio's read-only service runtime behind
  `/run/flatpak/pulse/native`, supplies the exact `PULSE_SERVER` and
  no-autospawn/no-shm client configuration, and never exposes
  `/dev/snd`. Mounting the directory rather than one socket inode lets a
  later connection from the same jail resolve the replacement after a
  daemon restart. The daemon alone receives playback nodes — direct ALSA
  would bypass per-app mediation.
- **Accessibility: the a11y bus, per `applications/accessibility.md`.**
  `GTK_A11Y=none` is the v1 setting and a stated gap rather than a
  permanent one; `applications/accessibility.md` designs the bus and
  registry that lets it come off, and it is not silently redirected at a
  host bus in the meantime. Portals do not substitute for it.
- **Extensions** — `.Locale` yes; `.GL.default` for an application whose
  policy grants `devices=dri`. The base 25.08 runtime carries no GL
  driver, not even llvmpipe, so the extension is the only route to a
  driver (`applications/hardware-rendering.md`, "Client drivers"). Codec
  extensions (`codecs-extra`, the former `.openh264` and `.ffmpeg-full`)
  are not admitted: the maintainer chose free codecs only. `merge-dirs`,
  `subdirectories`, `add-ld-path`, `versions`, `autodelete` and
  `no-autodownload` are parsed, and **unknown extension directives are
  refused rather than ignored**.

**On-demand Rust.** The image's `/bin/rustc`, `rustdoc`, `cargo`,
`cargo-clippy`, `clippy-driver`, `rustfmt` and `cargo-fmt` launch the
`td-net rust` applet, also named `/bin/td-rust`. No compiler, LLVM or
standard-library archive ships in the root image. `/etc/td-rust.tsv`
contains the running deployment's five upstream component URLs and
SHA-256 pins, version and td runtime paths. These are generated from the
recipe pins. The account may prepare Rust explicitly with `td-rust
fetch`; `td-rust path` also prepares it and prints its root. Development
workspace jails bind this public configuration read-only with their
other compiler configuration and retain their existing network and
writable-home permissions. Isolated reviews prepare the account cache
before confinement, copy it into their existing executable scratch, and
select that copy through the controller's typed compiler field
(`td-agent/DESIGN.md` §2). Their HOME stays noexec and their network
stays isolated; they never mount or hardlink the account cache.

First use downloads all five components with a shared 30-minute deadline
and a 512 MiB bound per archive, verifies every checksum before unpacking,
and uses `engine/src/rust_dist.rs` and `engine/src/elf_edit.rs` to assemble
and retarget exactly those pinned tools onto td glibc. This is the sole
runtime ELF-rewriting exception: application admission still never rewrites
ELF. Recipe builds use the same transform with their declared store inputs.
The shared tar readers are in `engine/src/tar.rs`; no external unpacker runs.

The toolchain lives under `$HOME/.td-rust/<configuration-sha256>`, behind an
account-owned 0700 directory and a kernel file lock. Staging is private,
fully synced and renamed into place only after assembly succeeds. Failed
or interrupted staging is discarded on the next attempt. Cached use checks
the completion identity and executable shape without a network request;
it does not rehash the whole toolchain and does not protect against the
same account modifying its cache. A damaged published cache fails closed;
removing that version directory permits a fresh download. The configuration
format version must change if a transform change invalidates existing caches.
Updates and rollback select their own configuration identity; old caches
remain available, and the user may remove them when no longer needed.

---
