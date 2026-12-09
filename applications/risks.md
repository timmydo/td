# Risks, unknowns, refusals

One part of `APPLICATIONS.md`, which holds the model, premises and
trust boundary and lists every part; read it first.

Ranked by how likely they are to change the plan:

1. **Seed repackaging turns out to be lossy.** The seed path
   (`applications/packages.md#the-seed-path`) assumes a foreign deploy
   tree is a self-contained `files/` hierarchy that runs given its
   runtime. If some application needs install-time work that upstream's
   tooling performed — a post-install step, a generated cache, a path
   baked at deploy time — the recipe has to reproduce it, and each such
   case is bespoke.
2. **The deny list's misses**, whose failure mode is silent while its
   false hits are loud. Mitigated by matching upstream's decade-tested
   list, by isolating System V IPC in a private namespace,
   and by each divergence being individually argued so review can attack
   it row by row.
3. **Broker policy equivalence with `xdg-dbus-proxy`** — a subtle
   divergence is an app that works in testing and hangs on a filtered
   signal in life. Mitigated by a pure, vectored policy engine and the
   real-GLib-client harness.
4. **The curated set's maintenance cost is td's**, which is the
   standing cost `applications/build-first.md` accepted rather than a
   surprise. A seed bump is a pin review plus a rebuild; the risk is
   that it is *nobody's job* by default, and the mitigation is that
   every package's pin is a reviewed line in one file rather than an
   update policy in code.
5. **Nested-namespace identity**, **PID-1 semantics** under Firefox's
   process tree, **performance** on a software compositor, and **storage
   capacity** for a store holding several runtimes.

**Never implemented:** app building or `flatpak-builder`; a target-side
repository client of any format
(`applications/packages.md#deliberately-not-built`); a setuid `bwrap`,
`fusermount` or helper of any kind; `libflatpak`, libostree, GLib, GIO,
libseccomp, libwayland or GPGME as td dependencies; a seed admitted
without a reviewed pin, or a sandboxed-application package presented as
source-provenanced; `apply_extra` or any post-install script; runtime
ELF rewriting; device nodes, setuid bits, file capabilities or security
xattrs from app payloads; blanket host/home exposure; the system bus;
X11 and Xwayland; dmabuf on an fbdev backend; a Documents portal backed
by a retained privileged process; fake success from PipeWire, camera,
screencast, print, audio or inhibit; and "best effort" acceptance of an
unknown permission or trust directive.

---
