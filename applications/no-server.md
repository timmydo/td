# No server infrastructure

One part of `APPLICATIONS.md`, which holds the model, premises and
trust boundary and lists every part; read it first.

A constraint rather than a design, stated because several decisions above
turn on it.

**td must not require its maintainer to run any service.** Not a package
repository, not a binary cache, not an update server, not a mirror. td may
host, as `AGENTS.md` principle 5 states, but every build and every
installed system must keep working when td's hosting is gone.

What this permits, and it is enough:

| need | how it is met | who runs it |
|---|---|---|
| recipes, pins, versions | a git checkout of `td`, pulled (`applications/updates.md`) | a git forge — td's forge, `origin`, publishes main to GitHub and a backup mirror |
| sources and seeds | pinned URL + `sha256` at **upstream's own** location | upstream |
| relief from a throttled upstream | the optional digest-keyed source mirror on `releases.tdlinux.org`, asked before the pin's URL (`net/MIRROR.md`) | td, optionally; a build without it fetches upstream |
| local download reuse | `td-feed`, a shared host-side cache across worktrees | nobody — it is a dev-host daemon, not a public service |
| built artifacts | built locally from the recipe graph | nobody |

`td-subst` is the exception that proves it: a signed binary cache exists
in the tree, and **nothing populates it**. That is not an oversight to
correct. A binary cache is precisely the piece that
would demand hosting, and td has done without it by building locally.

Three consequences that are easy to violate by accident:

1. **Never pin an artifact td produced.** A pin is a URL plus a hash, so
   pinning a locally-assembled tree means publishing it somewhere.
2. **Prefer upstreams that publish plain files.** Where a project ships only
   through a repository protocol of its own — a Flatpak runtime through
   OSTree, say — the choices are a distro's plain package files, building
   from source, or `applications/updates.md#flathub-applications`'s
   run-time fetch of upstream-hosted objects under signature and
   admission rules. Never host a repackaged copy.
3. **td's static release site serves two optional things.** Signed system
   images: `net/RELEASES.md` specifies a static signed release repository
   and chunk reuse. The desktop image bundles the official public publisher
   root and `https://releases.tdlinux.org`; td-admin initializes that policy
   only when none exists (`td-update/ADMIN.md`). No periodic publisher
   activity is required to keep existing signatures valid. And a mirror of
   pinned upstream bytes, unmodified and keyed by SHA-256, which source
   fetches try before each pin's own URL (`net/MIRROR.md`). Source builds
   remain independent of both: source recipes do not pin or consume release
   artifacts, and no pin names the mirror.

The scale at which this stops being sufficient is worth naming so the
decision is revisited deliberately rather than suffered: **a second
machine that does not build its own software.** At that point either it
becomes a build host too, or something must serve it artifacts, and
`applications/no-server.md` is what has to be reopened rather than
worked around.

---
