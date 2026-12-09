# Applications on td

This is the normative design for running third-party graphical
applications (Firefox, darktable, GNOME apps) inside td's own Wayland
compositor: the package format, identity, confinement, permission model
and state contract, and the components that implement them — `td-jail`,
`td-busd`, `td-portal` and `td-audio`.

The one compatibility claim, deliberately narrow, which no commit message
may widen by accident:

> The curated Firefox package and its declared runtime ship in the image,
> launch without host `/usr` or host libraries, and commit a Wayland frame
> that `td-compositor` paints to the framebuffer.

That implies nothing about audio, printing, cameras, screencast, X11,
arbitrary document access, GPU acceleration, or any application beyond
the one named.

## The model — a curated hybrid

Applications are **built by td recipes**, not installed from an open
repository. A recipe either **seeds** from a prebuilt upstream artifact
pinned by URL and `sha256`, or builds from source; the two produce the
same kind of package and the choice is per application
(`applications/packages.md#the-seed-path`).

The cost of curation is that the set is td's to maintain: a seed bump is a
pin review plus a rebuild, and no application td has not packaged can be
installed at all.

## Premises

Settled by the maintainer; these are premises, not conclusions.

1. **Packages ship in `/td/store` with the image**; only writable state
   lives in `~/.td/app`. A source-built application has no install
   step. A Flathub application the image declares
   (`applications/updates.md#flathub-applications`) is installed only
   when the session owner asks td-software: td-software asks root's
   fixed `application-cache` operation to fetch that reviewed,
   image-declared application into its own account's cache and its
   runtime into the runtime store, admitted under
   `applications/updates.md#flathub-applications`'s rules, and that
   operation is the one installer. There is still no package repository,
   no mutable registry and no install of anything the image does not
   declare. Choosing which installed application to run needs no
   authority beyond the user's own launcher.
2. **The first application-capable `td-jail` carries seccomp**, as part
   of the same surface (`unsafe/td-jail.md`).
3. **Portals are `td-busd` + `td-portal`**, outside the compositor
   process (`applications/portals.md`).
4. **Per-app uids are the identity direction.** An unprivileged process
   may write only an identity `uid_map`, so this needs `CAP_SETUID` in
   the parent namespace and therefore a privileged component.
5. **GPU acceleration is required**, not eventual
   (`applications/hardware-rendering.md`).
6. **Resource caps are required** — *"I don't want firefox eating all my
   RAM"* (`applications/resource-caps.md`).
7. **Keep an open path to other architectures.** Every UAPI layout here
   is x86-64-specific and is marked as such.
8. **The kernel prerequisite (`applications/kernel-prerequisite.md`)
   and the `unsafe/td-jail.md`, `unsafe/td-busd.md` and
   `unsafe/td-profiler.md` surfaces are approved.** Approving a surface
   approves its existence, not its contents: each still lands with its
   own `unsafe/` record, value-pinned roster and confinement tests.

## Trust

A third-party application is a **third zone**. Zone one is the target
graph, built from pinned sources by the Debian build root's and the
upstream Rust toolchain's compilers, with imported Debian glibc/libgcc;
zone two is the host control plane;
zone three is a foreign prebuilt application, confined to one jail.

Zone three lives **in** `/td/store`, admitted by the
`applications/packages.md#the-sandboxed-application-marker` marker
rather than excluded by a layout. The marker's job is to keep the
property that matters while giving up the one that cannot be kept: a
foreign payload is never a tool, compilation or execution input to
anything td builds, its `PT_INTERP` is absent from the image root so it
cannot be executed outside a jail, and it is excluded from the
provenance claim in a way a closure query can check.

The claim that results is narrower than "the store contains no foreign
binary", and the narrowing is deliberate:

> td's target graph contains no foreign binary other than its
> declared build-tool and runtime trust roots, and no foreign APPLICATION binary is an
> input to anything td builds. A curated set of applications ships in
> the store as marked sandboxed-application outputs — foreign prebuilt
> payloads that bring their own root and libc, are consumed by nothing,
> and are reported as such. td RUNS them behind td-owned namespace,
> seccomp, D-Bus, portal and Wayland boundaries.

"Runs them behind" rather than "they execute only behind":
`applications/packages.md#the-sandboxed-application-marker` shows that
nothing prevents the bytes being executed another way, and a claim this
document cannot keep is worse than the weaker one it can.

The sandbox does not *make* an application trusted; it bounds what a
compromised one reaches.

## Parts

The design continues in one file per part under `applications/`. Read
the part a task reaches. Other documents cite a part by its file and a
section by its anchor, for example
`applications/packages.md#the-seed-path`.

- [The kernel prerequisite](applications/kernel-prerequisite.md)
- [Architecture and crate split](applications/architecture.md)
- [Packages](applications/packages.md)
- [The td-jail sandbox](applications/jail.md)
- [The td-busd D-Bus broker](applications/bus.md)
- [The td-portal portals](applications/portals.md)
- [The Wayland protocol gap](applications/wayland-gap.md)
- [Everything the app expects to find](applications/app-environment.md)
- [Testing and proof](applications/testing.md)
- [Milestone ladder](applications/milestones.md)
- [Risks, unknowns, refusals](applications/risks.md)
- [Audio](applications/audio.md)
- [Privilege separation and the threat
  model](applications/privilege-separation.md)
- [Hardware rendering](applications/hardware-rendering.md)
- [Settled questions](applications/settled-questions.md)
- [Resource caps](applications/resource-caps.md)
- [What to build first](applications/build-first.md)
- [Accessibility, and AI agents as a first-class
  consumer](applications/accessibility.md)
- [Updates](applications/updates.md)
- [Host mode](applications/host-mode.md)
- [No server infrastructure](applications/no-server.md)
- [Private-home development frontend](applications/private-home-frontend.md)
