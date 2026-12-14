# Testing and proof

One part of `APPLICATIONS.md`, which holds the model, premises and
trust boundary and lists every part; read it first.

Layered as the compositor's tests are — pure models, adapter fixtures,
packaged selftest, boot oracle — with **network never in the gate**.

1. **Host tests**: manifest round-trips, refusals, and identity-name
   validation, including every rejection (path separators, leading dash,
   `.`, `..`, over-length, empty), are tested with the build-time manifest
   API. Alias validation is part of that manifest surface. Permission-file
   round-trips, canonicalization, typed construction, bounds and every
   closed-vocabulary refusal are tested with that format's typed schema.
   The D-Bus codec must cover both endian modes with malformed bodies, spoofed
   senders and serial-wrap boundaries; the auth state machine;
   name-queue transitions; match-rule evaluation; portal Request/Session
   lifetimes; the popup constraint solver, table-driven; and the BPF
   program through the test interpreter.
2. **Recipe-side seed tests.** A seed recipe's checks assert that the
   pinned archive unpacks to the declared tree shape, that the entry point
   exists and is executable, that the declared runtime resolves, that no
   setuid bit or device node survives, and that the ELF is fully static or
   names the runtime's interpreter rather than the host's. The first seed
   takes the static branch; the dynamic interpreter/library branch arrives
   with the first toolkit seed. These are ordinary recipe checks and run in
   the ordinary recipe gate.
3. **Jail**: the three seccomp layers of `applications/jail.md`, source
   invariants pinning the parent-death/containment ordering and a
   behavioral parent-death regression, plus in-QEMU assertions from
   *inside* a jail — `getuid()==1000`, `/proc/1/exe` is td-jail, host
   processes absent, `/app`, `/usr`, and `/etc` reject writes,
   `/td/store` and the target-root `/etc` sentinels absent, `/dev/fb0`
   and `/dev/input` absent, a large `/dev/shm` mapping works,
   `memfd_create` works, both sockets work. The transition-only probes
   deliberately begin after the application bootstrap. The lower-level
   synthetic fixture traverses both layers in dedicated jail tests; the
   system-image oracle traverses them with Firefox.
4. **Broker conformance**: committed byte streams with expected decode
   and routing; policy tests driving a fake sandboxed peer through an
   injected identity resolver (a trait, precisely so the test stays
   pure); descriptor counting; saturation refusals. Plus a **non-gate
   developer harness** pointing a host `busctl --user` or GLib client at
   td-busd — real foreign-client interop, not td talking to itself.
5. **Portal round-trips.** The Settings slice has pure dispatch tests
   for the exact nested dictionary, version variant, `Read`, namespace
   filtering, invalid calls, and the closed settings file. Request tests pin
   caller-derived paths, export-before-reply ordering, directed exact denial,
   owner-only `Close`, capacity, collision, retirement and departure cleanup;
   the independent live client below pre-subscribes before the real call.
   Portal-manager scene and runtime tests independently prove centred floating
   geometry, layout removal and restoration, workspace retention, activation,
   modal keyboard/pointer routing, application/dialog popup stacking,
   newest-first reveal, pre-existing pointer-grab release accounting, preserved
   fullscreen/focus/lone-window presentation, and inheritance from a floating
   portal parent. FileChooser tests pin its bounded option parser, broker
   credential query, fail-closed non-Firefox identity rule, directed success
   body, and the pure dialog model's grant confinement. A live socket-pair
   compositor supplies the exact registry and keymap descriptor, consumes the
   real shared-memory frame, injects a physical key, and observes the selected
   guest URI after the dismissal handshake. The full-system QEMU oracle then
   drives Firefox's native Open File command, matches the portal's
   presented-frame dimensions and checksum to the captured modal pixels,
   accepts the selected file physically, and validates the exact resulting
   `file:` URL, MIME type and bytes in Firefox content.
   Session-producing and later UI interfaces still need socket-pair coverage
   for their own asynchronous cancellation and disconnect cleanup, positive
   unconfined identity, pid-reuse and start-time rejection,
   nested-mount-namespace attribution, screenshot pixel and PNG hashes, and
   inhibitor acquire/readback/release/crash-cleanup.
6. **The offline QEMU oracle — the centrepiece.** Its synthetic
   static/empty-runtime jail and first-pixel fixture is lower-level host
   regression coverage with no `/bin` name, service, application-registry
   row or launcher role in the system image. Its executable personality
   remains inside the copied `td-compositor` store output. The image
   selects Firefox's declaration, whose account fetches the app and
   runtime (`applications/updates.md#flathub-applications`), exposes it
   through td-authd's argv[0] launch of td-jail, and under the oracle's
   token starts it under supervision on a fixed document served by the
   guest-local HTTPS fixture. An exact QEMU kernel token selects a fresh
   `/run`-backed automation profile and the document; ordinary boots
   retain Firefox's own profile and first-run flow. `td-compositor`
   publishes its private observation endpoint only after a surface
   asserting the exact `org.mozilla.firefox` XDG app id or one of its
   bounded active subsurfaces commits a buffer with at least 4,096
   opaque exact-magenta pixels in its left half and 4,096 opaque
   exact-lime pixels in its right half from the fixed two-panel document
   background, and the framebuffer paint accepts the complete compound
   window. The scan and endpoint carry bounded pixel and per-client
   resource high-water evidence. An independent trusted evidence unit
   requires that record, a currently live Firefox jail's cgroup-cap
   readback and a revalidated process with an exact same-cgroup
   `-contentproc` argv token, publishes the evidence file, requires
   Firefox's own Wayland, Software WebRender and fallback sandbox report
   plus nested filters in every reported live child role, emits
   `TD-FIREFOX-FIRST-WINDOW-READY` and `TD-FIREFOX-HTTPS-CONTENT-READY`
   followed by `TD-FIREFOX-SUPPORT-READY`, then publishes a completion
   record that lets the autotest greeter exit. The host oracle requires
   all three exact markers, a kernel record on a line's end aside, on every system
   boot. The separate operator-run network oracle, `native-boot-net`,
   attaches td-vmm's user network (td-vmm/DESIGN.md, "User network").
   Guest-initiated traffic can reach the operator host's loopback
   through `10.0.2.2`, reachable LAN services, and the public network;
   there is no host-to-guest forwarding. After td-netd's DHCP, DNS and TCP checks and Git's
   verified HTTPS query, the same evidence transaction opens one bounded
   Marionette session in the jailed Firefox, navigates to
   `https://git.kernel.org/`, and requires a complete HTTPS document on
   that exact origin with status 200 and a nonempty body. Only the exact
   standalone `TD-FIREFOX-NETWORK-HTTPS-OK` line, printed before the
   evidence completion, satisfies the host oracle. The session and every
   protocol byte share a 60-second deadline; a navigation error,
   certificate error, non-200 response, wrong final origin,
   error-document URI, empty document, malformed reply or failed session
   cleanup drops the marker. This test remains operator-run because
   upstream reachability is not a reproducible build input. The ordinary
   headless system oracle's NIC carries its applications' fetch from the
   host's feed; its evidence does not depend on public reachability. The
   evidence unit is not a dependency of `bootsuccess`, so user-owned
   state cannot decrement the deployment attempt counter. The
   application has no terminal or console descriptor with which to forge
   that evidence or alter terminal state. In the closed boot topology
   those independent facts are evidence that the imported loader and
   Firefox reached a painted HTTPS document frame through the production
   package, runtime, broker, jail and compositor path while that
   role-token process remained in the instance. The probes do not bind
   the Wayland peer to the cgroup instance, and both XDG fields are
   client-asserted. The markers also do not prove exact text or glyph
   rasterization, input, portal use by Firefox, external-network
   isolation or audio. The dedicated outer-filter helper issues a direct
   in-guest `mount(2)` on the target kernel, requires `EPERM`, and the
   bounded audit interval attributes that denial to the helper before
   its same-pid Firefox exec. The capability readbacks and
   standard-filter interpreter remain the structural checks. The
   broker/portal slice independently calls `Properties.Get(version)` and
   `Settings.ReadAll` through the bus and reads the latter's **direct
   reply** — `ReadAll` is a synchronous method returning `a{sa{sv}}`,
   NOT a Request-producing call, so an oracle that waited for a
   `Request.Response` would hang forever on a portal that was working
   perfectly; it is the kind of error that presents as "the portal is
   broken". It byte-compares the replies to `/etc/td-portal-settings`
   and emits the exact `portal-evidence: TD-PORTAL-READY namespaces=2
   settings=11 version=1` console line. It separately pre-subscribes to
   a caller-derived path, calls version-1
   `Background.RequestBackground`, requires the method reply before the
   directed denial signal, byte-compares response 2 and its false
   results, and emits exact `portal-evidence: TD-PORTAL-REQUEST-READY
   response=2`. It also byte-compares live introspection and requires
   exact discovery and direct refusal replies for `ScreenCast`,
   `RemoteDesktop`, `Camera`, `Secret`, and `Print`, then emits exact
   `portal-evidence: TD-PORTAL-UNAVAILABLE-READY interfaces=5
   error=UnknownInterface`. These prove live routed portal exchanges,
   not that Firefox made them.
7. **Recipe tests**: every new crate — `td-jail`, `td-busd`, `td-portal`,
   `td-audio` —
   stays a dependency-free roster crate and is picked up by
   `builder/src/affected.rs`'s tree-derived gate roster — which happens by
   existing as a `td-*/Cargo.toml`, with its `Cargo.lock` committed; the
   kernel config contains every required option; the real system-image launch
   needs no installation or package fetch; packages are read-only in the jail;
   host sentinel paths are absent; and no separately injected test executable
   enters the closure. The autotest-only Firefox listener argv and privileged
   evidence unit remain behind the closed kernel-token path. Shipped
   unprivileged probe verbs remain callable on an ordinary boot like the
   resource-cap probes, but have no listener or volatile trust files and
   therefore cannot produce support evidence there.
8. **The `applications/packages.md#the-sandboxed-application-marker`
   marker's own tests, which are the ones this design most depends on**
   and which nothing else in this list covers:
   - a recipe naming a marked path in `inputs`/`native_inputs` rather
     than `payload_inputs` is a planning-time refusal, in both plan
     builders for a marked recipe output, with a marked source pin refused
     earlier at the recipe-eval/catalog boundary before the private
     builder backend;
   - a `Step::Run` argv expanding a `payload_inputs` path is a refusal —
     the pure argv/template audit, over every field the builder expands
     (including `Run` environment values), since this is the assertion
     whose violation is otherwise silent;
   - the interpreter assertion: the first seed is proved fully static, which is
     also a concrete demonstration that an interpreter cannot prevent direct
     execution outside a jail. The later dynamic payload's `PT_INTERP` must be
     absent from the built image tree and is asserted against the image, not
     assumed;
   - the closure query reports every marked path, and the set matches
     the reviewed pin list exactly — including the application→runtime
     edge, which exists only because the spec carries the runtime's full
     store path. `ripgrep-seed`'s check binds the recipe-graph and
     registered-store queries' answers, proves the exact
     app→`empty-runtime` collector edge, and reports its reviewed archive
     as a build-only provenance input rather than a retained runtime path;
   - metadata normalization, checked for the first seed: no
     setuid/setgid bit, file capability, security xattr, device node or escaping
     symlink survives packaging;
   - a package's launcher name collides with no applet farm.

## Before anyone writes "Firefox runs"

The automated markers above deliberately do not claim this whole section.
They prove package selection, jail execution, XDG app identity, attributed
HTTPS pixels, the declared guest-local NSS path, renderer selection, the
global fallback sandbox facts, nested filters in every reported live required
process role, and the staged physical-input subset of item 7. The complete
browser claim also proves the fixed guest-local HTTPS download through its
declared writable grant and native Open File portal round-trip. It still
requires the remaining isolation and stage-1 teardown evidence below.

A recorded proof naming exact hashes for the Firefox package, its
runtime package, the pinned seed archives behind both, and the td kernel
and image commits — showing:

1. a clean **first launch of the shipped Firefox package** from the built
   closure — what is proved is that the deployment carrying it boots and
   the application starts — offline, with **no EXTERNAL network reachable
   from the guest at any point**: the HTTPS origin is part of the fixture
   rather than part of the internet (see item 6), so what is asserted is
   what td actually cares about: nothing is fetched from outside the test;
2. every package in the resulting closure reporting its provenance tier,
   and the set of marked entries matching the reviewed pin list
   exactly;
3. no host `/usr`, framebuffer, input node or raw disk in the app's
   mounts or process maps — and **neither `/td/store` NOR `~/.td`
   visible as a directory**, only the application's own package and
   runtime bound at `/app` and `/usr`, and its own state at `$HOME`. Both
   halves are needed. Packages are in `/td/store` per
   `applications/packages.md#where-packages-live` — so that assertion
   covers them and td's own binaries together — and `~/.td` is asserted
   separately because `~/.td/app` is every other application's STATE:
   cookies and sessions, which is the disclosure per-app uids exist to
   stop;
4. main and content processes inside the jail; `about:support` reporting the
   expected global sandbox capabilities and configured/effective level; and
   every live content, GPU, socket and media utility class reporting
   `NoNewPrivs: 1`, seccomp mode 2 and at least two stacked filters, with
   content and a media class always required and the socket role required
   on builds with that process architecture (`applications/jail.md`). Firefox's
   support page does not expose a per-class level on Linux, so claiming that
   it did would be a false oracle; the per-process status is what proves the
   inherited td filter did not replace Firefox's own filter
   (`applications/jail.md`);
5. `about:support` reporting Wayland and Software WebRender, checked in the
   automated support snapshot together with item 4's sandbox evidence;
6. one HTTPS page loading and rendering — served by a **declared
   in-guest TLS origin**, not from the public internet: a fixture server
   on the guest is td-net's `td-test-https` applet, the rustls and
   `td-primitives` the crate already links. A trusted
   autotest-only boot service runs its `mint`, which generates a one-day
   ECDSA P-256 CA and localhost server identity under `/run`; the CA's
   private key exists only inside that process, and neither the server's
   key nor any certificate survives the boot or enters a recipe output.
   Before minting it, the same privileged service runs td-netd's DHCP-free
   loopback operation, so origin readiness has an explicit localhost
   dependency and does not wait for a NIC. `td-jail`
   admits the exact root-owned,
   mode-0444 CA/policy pair only for Firefox and only when its own bounded
   `/proc/cmdline` parser sees the exact `td.autotest=1` token, revalidates
   their descriptor identity, and binds them into its otherwise synthetic
   immutable `/etc` as the supported `Certificates.Install` enterprise
   policy. Firefox therefore
   imports the CA into the fresh test profile's NSS database. The exact
   magenta/lime document paint cannot occur unless NSS accepts that chain and
   hostname. Ordinary boots create neither pair and expose no Firefox policy
   subtree. The CA is never added to the shipped bundle, and adding it to the
   bundle would not work either: Firefox trusts NSS's own roots and does not
   read `/etc/ssl/certs/ca-certificates.crt`, so a fixture that put the CA
   there would fail with `SEC_ERROR_UNKNOWN_ISSUER` and look like a
   confinement bug. "A valid public certificate" is unreachable under
   item 1; it is also the wrong requirement, since what this item proves
   is that NSS initialises,
   the TLS stack runs inside the jail, and the renderer paints a real
   page — none of which needs the certificate to chain to a public root.
   The fixture does not disable certificate verification. Before Firefox
   starts, its readiness probe independently validates the same origin with
   the generated CA and refuses a failed chain. A Firefox that rendered with
   verification off would prove nothing about the part that could plausibly be
   broken by confinement. The fixture listener binds IPv4 loopback only.
   `td.autotest=1` is an internal harness mode and is unsupported on a physical
   or otherwise attached machine. Beside it, `td.vgem-dmabuf=1` runs the one
   root test unit that drives the compositor as a client, `dmabuf-evidence`:
   its probe exists only on the disposable test volume, opens vgem's
   root-only card node as root and drops to the human's identity before it
   connects (`applications/hardware-rendering.md`, "Testing"). Every boot
   that starts the applications fetches them from the host's feed
   (`applications/updates.md#flathub-applications`): the system oracles
   from a private td-vmm feed guest over a socketpair, and the network
   oracle, the one plan whose evidence is public reachability, over
   td-vmm's user network, which forwards nothing inbound. Its guest
   therefore retains outbound DHCP, DNS and HTTPS without making the
   fixture reachable from the host or an external network. It also makes the
   already-painted jailed Firefox leave the local origin, complete a
   public HTTPS navigation, and validate the resulting content document.
   This complements rather than replaces the local origin: the local
   page is deterministic framebuffer and private-NSS evidence, while the
   public page proves the shared-network jail, resolver and public NSS
   trust path. The interactive `td-recipe-eval run` path uses QEMU's
   explicit user-network backend, so a normal Firefox session can
   browse. Its guest-initiated reach includes the operator host and LAN;
   it adds no host-to-guest forwarding surface;
7. **keyboard, pointer, cursor, wheel, and a right-click menu opening and
   dismissing** in the first full-system boot. The host drives td-vmm's
   keyboard, tablet and screen sockets after Firefox's privileged test
   session has installed fixed content and chrome listeners. It
   moves the existing virtio tablet into the Firefox tile, types `x`,
   scrolls, and right-clicks in separate acknowledged input frames.
   Tablet and PS/2 acknowledgements do not order their separate guest
   devices. The host therefore sends the first tablet position, waits
   for Firefox's compositor-observed cursor, sends the second in-window
   position, then waits for a bounded content probe to require a trusted
   motion event targeting the test input in that second position's fixed
   surface-local X band, document focus, and the still-focused test
   input. The proof-only transparent input spans the content viewport
   vertically, so target identity proves the point is web content
   without guessing Firefox's internal chrome offset. The host then
   physically clicks that already-attested input point to establish the
   compositor's keyboard focus before crossing from tablet to PS/2
   input. Only that ordered click admits the key, wheel, and right-click
   frames. Each post-injection Marionette script waits at most twenty
   seconds for its event state within the probe's enclosing sixty-second
   deadline. Under TCG the guest can observe bounded repeats even though
   the host sends one acknowledged key-down/key-up command, so Firefox
   accepts one through four `x` characters and refuses zero, another
   character, or a fifth. It then requires pointer motion, input event,
   positive wheel event, document scroll, content context event, and its
   native `contentAreaContextMenu` `popupshown` state before emitting
   the intermediate marker. Only then does the host move into td-term
   and click; the final Firefox session requires `popuphidden` and
   closed popup state. Independently, the compositor emits one bounded
   marker only after the exact client whose painted content satisfied
   readiness selects and successfully repaints a non-null cursor image.
   Exact line parsers require every staged marker, a kernel record on a
   line's end aside, and the guest greeter cannot finish the
   input-enabled boot before the final atomic completion record. Other
   boots expose no QMP socket or Marionette input probe. td-term
   supplies a bounded core data-device source: pointer drag selects and
   visibly inverts cells, `Control+Shift+C` offers three text MIME
   types, and a socket-backed SCM_RIGHTS regression receives the exact
   selected bytes and EOF without reopening the descriptor. After the
   menu closes, the host waits for td-term's keyboard-focus
   acknowledgement, injects `Control+L`, and physically types `Welcome`.
   td-term emits a bounded target marker only after a frame containing
   that exact word is visible; the marker carries the settled grid, row
   and column. The host converts those cells through the fixed workspace
   geometry, and drags the inclusive word. A second exact marker waits
   for the highlighted frame before the host injects the copy chord; it
   then waits for `TD-TERM-CLIPBOARD-READY bytes=7` evidence before
   returning focus to Firefox. Separate bounded content sessions arm and
   acknowledge that physical refocus. The clipboard stage's chrome
   session announces itself before the host injects `Control+L`, since
   opening it moves focus into the page. Its bounded focus wait may
   lapse at most twice, each time publishing an ordered exact retry
   marker from the same session. The host consumes them only while
   awaiting URL-bar arm, injecting at most two additional physical
   `Control+L` chords; a third lapse is terminal, and the input unit
   announces it so the host stops the boot. One continuous
   browser-chrome session then emits `TD-FIREFOX-CLIPBOARD-ARMED` only
   after the URL bar reports focused with its complete prior value
   selected, stays live while that gate admits physical `Control+V`, and
   emits `TD-FIREFOX-CLIPBOARD-OK` only when every nonempty event
   carries exact `Welcome` text and the URL bar contains one or more
   exact copies, bounded above by all paste events and below by events
   exposing exact data. This accounts for Firefox's asynchronous default
   action when an event exposes an empty `DataTransfer`. One
   guest-acknowledged retry is permitted only when the first command
   boundary exposes one through four empty events and leaves the
   selected URL unchanged; the two commands and at most eight total
   events are hard bounds, and any other nonempty text is fatal. Each
   command ends with a separate Shift tap, and the chrome listener must
   observe that ordered keyup before classifying its batch; no sleep
   substitutes for that boundary. td-term independently emits
   `TD-TERM-CLIPBOARD-SENT bytes=7` only after writing that exact proof
   payload to Firefox's supplied endpoint; closing the endpoint then
   delimits the transfer. Together these records prove the compositor's
   cross-client offer, Firefox's MIME receive and the supplied endpoint,
   not merely that td-term admitted its own source. No sleep stands in
   for an acknowledgement.
8. **a download reaching the explicitly granted directory.** The
   authenticated guest-local HTTPS document exposes one fixed download link.
   A bounded content-context probe verifies its exact URL and filename, focuses
   it, and admits one real emulated Enter key only after publishing an arm
   marker. It accepts one through four trusted key events under TCG, suppresses
   every default action after the first, and requires exactly one trusted link
   activation. A following physical Shift keyup is the ordered command boundary,
   so delayed repeats are observed before success. The volatile Firefox
   profile selects its seeded `/home/td/Downloads` grant without a prompt.
   Outside the jail, a td-owned unprivileged probe then requires one stable
   regular inode at the corresponding `/var/home/NAME/Downloads` source,
   derived from the validated primary account:
   uid/gid 1000, no special or executable bits, no group/other write, one link,
   exact 23-byte size and fixture contents, unchanged path/descriptor identity,
   and no partial or duplicate proof name in a bounded directory scan. Only
   that probe emits `TD-FIREFOX-DOWNLOAD-OK bytes=23`, and the private
   input-stage record is written only after item 9. This proves Firefox's real
   HTTPS download path through the authenticated read-write grant; it does not
   claim a public-network download;
9. **the Settings portal, Request lifecycle and FileChooser succeeding.**
   The separate uid-1000 direct-reply/directed-signal oracle in item
   6 proves Settings and Request routing. In the input-enabled system boot,
   Firefox's reviewed package environment forces GTK's portal backend with
   `GTK_USE_PORTAL=1`; this is also the supported ordinary launch policy, not
   an autotest-only preference. The portal validates Firefox's bounded native
   filter list and accepts its matching selected `All Files` current filter
   rather than falling back to a native GTK dialog.
   Firefox content first exposes a full-viewport focus control. One trusted
   primary click must focus the document and reach its one-shot refocus
   listeners. A fresh bounded, read-only Marionette session validates that
   persistent record and current Firefox focus before it closes. Only then may
   the host send physical `Control+O`, invoking Firefox's native Open File
   command without a DOM picker call or synthetic file assignment. The oracle
   accepts only the exact broker-derived Request path and a presentation
   record sized to the compositor's centred dialog client, 960x562 at
   (160,141) on the 1280x800 output. It captures that virtio display through
   QMP, requires that client rectangle, the chooser's
   background, panel and selected-row palette with bounded pixel counts, and
   recomputes the portal's FNV checksum from that exact client rectangle.
   Only then does it inject Enter. The root-owned input oracle waits for the
   portal service's next captured exact successful-completion line in its
   volatile bounded log before a fresh Marionette session polls the
   already-delivered navigation result; no stale line or outstanding
   automation input can race the native command. Firefox must load the exact
   `file:///home/td/Downloads/td-firefox-download.txt` URL as `text/plain` and
   expose exact `TD-FIREFOX-DOWNLOAD-V1\n` document text before the final
   FileChooser marker and private input-stage record. Item 10 alone promotes
   that record to the greeter's atomic input completion. The portal marker
   follows its private manager acknowledgement, keyboard enter, shm release
   and frame callback, so neither a D-Bus-only stub, a hidden/non-modal surface,
   synthetic DOM assignment nor a directed response that Firefox never
   consumed can pass;
10. **five minutes of navigation with no compositor or bus disconnect.**
    After the physical-input and FileChooser proof, a separate
    root-owned unit waits for a private staging record; that record is not one
    the greeter accepts. The unit records Firefox's exact application-instance,
    main-process pid, and revalidated procfs start time for the `--marionette`
    token after requiring that process's installed no-new-privileges seccomp
    sandbox. A fresh authenticated bus connection records the broker GUID and
    enumerates the exact sorted set of unique connections whose broker-derived
    credentials carry `td.AppId="firefox"`, including each kernel pid. This
    identifies Firefox without assuming that its versioned remote-control bus
    name has one fixed spelling. The compositor readiness record carries a
    random generation for its own process. The unit then holds one Marionette
    session while alternating between two authenticated guest-local HTTPS
    documents every ten seconds.
    The first navigation occurs at time zero and the thirty-first no earlier
    than 300 seconds. Every navigation requires its exact URL and origin,
    HTTP-200 navigation entry, title, and fixed body marker; a failed or
    shortened sequence deletes the session and withholds success.
    Afterwards, all three records must be byte-for-byte unchanged. The bus
    GUID closes broker restart while unique names and pids close connection
    replacement. The compositor generation closes compositor restart, and its
    readiness answer is live-latched to the exact client which published it,
    so client teardown makes the second probe unavailable rather than
    replaying stale first-frame evidence. Only after all three continuity
    checks does the unit print
    `TD-FIREFOX-SOAK-OK minimum-seconds=300 navigations=31` and atomically
    replace the staging record with the completion the greeter accepts. The
    host QEMU oracle requires that exact line, a kernel record on its end
    aside. A fake-clock wire transcript
    permanently checks all 31 alternating commands, their IDs, content
    validations, ten-second schedule, five-minute floor, and cleanup without
    adding five minutes to the ordinary test suite. The real system boot
    remains the end-to-end timing and connection authority;
11. **blocked syscall probes still blocked in the outer app process, with no
    unrostered denial.** A dedicated physical-input proof variant
    compiles audit into the target kernel and enables it only for this run. The
    helper described in `applications/jail.md` executes all 19 blocked
    calls after td-jail installs its ordinary outer filter, then
    replaces itself with Firefox without changing pid or filter. The
    final root-owned unit queues an end barrier through the audit path
    after the complete physical-input workload and five-minute soak,
    then accepts only the bounded closed interval and exact
    `TD-FIREFOX-SECCOMP-OK probes=19` result described there. This
    proves the probes are blocked in the real outer application process
    and that every audited non-allow decision during the workload is one
    the compiled filter makes. The concurrent standalone boot-health
    probe's x32-write and i386-exit kills are excluded only under the
    exact identity, ABI, syscall, signal and action requirements in
    `applications/jail.md`. They contribute no Firefox probe evidence;
    every other record still requires the assigned external Firefox UID.
    Missing Firefox probes cannot be replaced by these standalone
    records. Asking for "zero EPERMs for syscalls outside the roster"
    would be vacuous: a deny list permits those calls. A false hit is
    instead a call wrongly placed *inside* the roster; audit cannot
    distinguish that policy mistake from an intended denial. Firefox
    completing the real workload is therefore the complementary liveness
    evidence, not a claim that audit can infer application intent.
    Roster misses remain invisible to this proof and are covered by
    `applications/jail.md`'s row-by-row construction and kernel
    configuration;
12. `kill -KILL` of stage 1 reaping the whole instance — td-jail's
    `--probe-kill-reaps`, on the unprivileged health leg beside
    the transition probe, and like that one it runs on every boot rather
    than only an autotest one. (The seccomp leg beside them does not: it is
    gated on a fixture staged only into the QEMU image.) It builds a real
    instance through the same `start_probe_instance` `--probe-transition`
    uses, so this is not a second, easier transition; stage 2 comes up as
    PID 1 with both `applications/jail.md` liveness mechanisms armed and
    spawns a descendant inside the namespace; the driver SIGKILLs stage
    1 and requires both host pids to stop executing — gone from `/proc`,
    or a zombie, which has exited and holds nothing but a pid-table
    entry — pinned by start time. The descendant is what makes it *the
    whole instance*: the driver never spawned it, and the only signal
    this probe sends goes to stage 1. It does resolve the descendant's
    host pid, by walking `/proc` for stage 2's child, because watching
    that pid leave is the measurement — the claim is about what this
    code does, not what it could do, since a process in an ancestor pid
    namespace with a matching uid can signal by host pid. The walk is
    the DRIVER's: stage 2 pivots in the mount namespace stage 1 created
    and shares, and `pivot_root(2)` re-roots every process in it, so
    stage 1's `/proc` shows the jail rather than the host once stage 2
    has reported. Stage 1 forwards only stage 2's host pid and the
    namespace pid stage 2 named. The driver spawns stage 1 rather than
    finding one so the kill is safe `Child::kill`; reaching a pid
    td-jail did not spawn would mean `kill(2)` with a real pid, and
    `unsafe/td-jail.md` pins that syscall to `-1`, so an outside-in
    probe would widen an audited syscall surface to test it. The probe
    also creates a dedicated `td-jail-cleanup-<random>` application leaf
    through the production `ManagedCgroup` and detached `CgroupCleanup`
    path. The separate prefix preserves Firefox's one-active-instance
    rule. Stage 1 keeps the real watcher pipe across its descriptor
    sweep, attaches the blocked stage 2 before releasing it, and passes
    the exact membership for stage 2 to read back. Before the kill, the
    driver twice requires stage 2 and its descendant to be the same live
    processes in that exact populated leaf. The watcher does not kill
    them: it waits for the liveness/PID-namespace teardown to empty the
    cgroup, then removes it. The marker is withheld until the driver
    observes that removal under a separate deadline. The source
    confinement regression pins the shared transition,
    attach-before-release, membership-readback, sole stage-1 kill, and
    final removal wait, while the every-boot target oracle is the kernel
    authority;
13. **audio PLAYING.** The audit-off physical-input boot's first trusted
    Firefox key starts exactly one 440 Hz Web Audio oscillator, schedules 1.2
    seconds at quarter gain followed by 500 ms at 0.001 gain on its exact 48 kHz
    audio clock, and records completion and closure before the input probe
    succeeds. The sub-oracle-floor tail keeps cubeb producing past td-audio's
    negotiated working target and 170 ms HDA ring before stream destruction
    can discard an accepted tone tail. The working target is never negotiated
    below that selected ring. The guest schedule is not playback evidence.
    That boot alone replaces the host-silent QEMU backend with an exact 48 kHz
    stereo S16 WAV sink. That proof-only codec disables QEMU's emulated
    gain/mute mixer, so the measured level is the playback daemon's alone
    (`applications/audio.md#reaching-the-hardware`, "The card's mixer");
    the guest still crosses the emulated HDA PCM transport. After clean
    VM exit finalises the header, the host refuses a missing,
    nonregular, malformed or over-512-MiB capture, derives the live
    ceiling from the selected timeout plus margin, and refuses a timeout
    needing more than that absolute bound before launch. It streams
    across the bounded boot-time silence, retains only the bounded
    active span, requires 900–1300 ms, a meaningful peak, per-channel AC
    energy, and no internal below-floor run longer than 64 frames. It
    requires the median of each channel's overlapping 100 ms-window
    zero-crossing estimates inside the narrow 435–445 Hz physical output
    band, then independently correlates both channels with one
    shared-frequency sine over those windows. Each channel must retain
    mean correlation of at least 0.85, with no more than seven sub-0.9
    windows in no more than two contiguous runs. Window-local phase
    therefore tolerates the measured bounded HDA startup and recovery
    regions without mistaking them for silence or requiring one phase
    across a device restart. Half-window overlap makes repeated
    boundary-aligned phase resets cross too many measured windows or
    runs; the shared frequency, energy, quiet-run and correlation checks
    still reject an unrelated or intermittent signal. The bounded fit
    admits the emulated HDA/WAV clock's measured rate difference. The
    guest evidence alone could pass with a dead audio transport and
    non-silence alone could pass on noise; requiring both ties Firefox's
    trusted Web Audio action through cubeb, the jailed Pulse socket,
    `td-audio`, ALSA, HDA and QEMU to the recorded waveform. Ordinary
    boots and the interactive runner retain the host-silent backend;
14. **unsupported portals unavailable.** The same unprivileged live
    portal client uses `Properties.Get(interface, "version")` and `GetAll`
    for `ScreenCast`, `RemoteDesktop`, `Camera`, `Secret`, and `Print`. td
    deliberately answers each discovery call with one exact
    `org.freedesktop.DBus.Error.UnknownInterface` string; GLib's reference
    implementation commonly uses `InvalidArgs` for an unregistered
    properties interface, but clients treat either error as unavailable.
    The client also calls one real entry member on each interface and requires
    the exact `UnknownMethod` refusal. It accepts every error only from the
    unique sender that supplied the preceding exact Settings reply, and it
    byte-checks live portal introspection and requires all five interfaces to
    be absent. A method return, extra error argument, other sender, other
    error, missing reply, or transport failure prevents the marker and fails
    every validated QEMU boot. This proves the service reports those
    capability-bearing interfaces unavailable instead of handing an
    application a fake PipeWire, input-control, camera, secret, or print
    result.

A screenshot alone is insufficient.

---
