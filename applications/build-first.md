# What to build first

One part of `APPLICATIONS.md`, which holds the model, premises and
trust boundary and lists every part; read it first.

**The security platform is model-independent, and it is the majority of
the work**: the kernel pins, `td-jail` and the per-architecture seccomp
framework, subuid allocation and a stable identity registry, `td-busd`,
`td-portal` and scoped file grants, `td-audio` with the microphone stub,
cgroup resource caps, the Wayland protocol ladder, the
virtio-gpu/dmabuf path, the permission schema and spec compiler, per-app
machine-ids, timezone policy, the bounded `Exec=` parser, and
`applications/accessibility.md`'s accessibility work. Months of work
with **zero decision risk**. Build that. Do not build a general
OSTree/OpenPGP stack or a 200-package desktop graph;
`applications/packages.md#the-firefox-deploy-tree-proof`'s bounded
exact-commit importer is the deliberately smaller exception.

**The sharpest formulation of the whole question, and the rule to
follow:** *the package provenance decision need not be irreversible; the
application identity, confinement and state contract must be.* Commit to
the second now; defer the first per application.

The experiments that settle what is left, none longer than a week:

| experiment | settles |
|---|---|
| a Meson-world pilot — recipes for `pkgconf`, Ninja, Meson, a native CPython, then GLib and a Wayland-only `gtk3-demo` | td's *actual* per-package source cost, the number with the widest error bars. Near a CMake recipe's cost and the source track is real; a multi-week fight per package and the hybrid is permanent posture |
| `glxinfo` inside a jail under td-vmm with the runtime's GL extension mounted | the GL extension mount and library path (`applications/hardware-rendering.md`, "Client drivers"), with llvmpipe because the guest has a framebuffer and no accelerated GPU |
| `RLIMIT_AS=2G` on Firefox; record the crash | closes the rlimits-versus-cgroups argument with data |

**Points of no return.** Landing a general GVariant/OSTree/OpenPGP
tower is one — sunk cost will argue for keeping it.
`applications/packages.md#the-firefox-deploy-tree-proof` selects only
the bounded exact-commit importer, not that tower. Landing
LLVM-with-Clang, Node and WASI toolchain recipes is the other, and pays
off only if source Firefox is genuinely pursued. Refusing a target-side
OSTree client remains the *reversible* commitment: if td later wants
target-side installs, the client can be built then, against a platform
that already runs the applications.
