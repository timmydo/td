# Milestone ladder

One part of `APPLICATIONS.md`, which holds the model, premises and
trust boundary and lists every part; read it first.

Each row is one landing or a small family, leaving the tree green.

| lands | visible result |
|---|---|
| in-jail activation | none |
| Wayland A: ARGB golden, single-pixel-buffer | none |
| **a pinned small GTK application as a seed package** | **first foreign-toolkit window** |
| runtime compatibility sweep | none |
| **the admitted caller's working directory**: stage 1 maps its own directory through a declared filesystem grant and passes the bounded canonical result to stage 2, which starts there or falls back to `/` if it cannot enter it. The stock root authority is the supported launcher; it starts from `/` and does not forward an operator's working directory. Direct human-UID application launch is refused. A later typed launch request must carry an admitted working directory to restore that operator flow. The jail's existing grant mapping and argv/refusal tests remain applicable to admitted callers | an admitted caller's directory is retained only inside its declared grant; stock launches currently start at `/` |

**Accessibility has no rung.** `applications/settled-questions.md` made
accessibility ("wanted") required while
`applications/app-environment.md` specifies `GTK_A11Y=none`, and it has
no rung, no interface and no acceptance test — which is how a required
thing quietly becomes a permanent one. It belongs before "daily usable",
it is the second-bus landing of `applications/accessibility.md`, and it
is not small.

**The ladder has no GPU rung, and premise 5 says GPU is required.**
Stated plainly because the two read as a contradiction and are not quite
one. The application tier delivers against td's **software** compositor:
Firefox is a Software WebRender window presented through runtime shm and
blitted by td's CPU renderer. The base runtime carries no GL driver, so
an EGL application in a td jail has none until the GL extension is
admitted (`applications/hardware-rendering.md`). Nothing here does
modeset, dmabuf import or direct scanout.

That is deliberate, and the reconciliation has two parts:

1. **GPU is a `ui-rolling` track, not an application-layer one.**
   DRM/KMS output, `zwp_linux_dmabuf_v1` and buffer leases are
   compositor work (`applications/hardware-rendering.md`), owned by
   whoever owns `td-compositor`. Putting them on this ladder would make
   the app tier wait on the display stack for something the app tier
   does not need in order to be correct — a sandboxed browser that
   renders in software is a *slow* success, not a failure, and it is the
   milestone that proves the whole model.
2. **The premise is about the destination, not the order.** "Required,
   not eventual" was the maintainer's answer to a draft that proposed
   shipping a software-only desktop and treating GPU as a someday item;
   it rules out *designing so GPU cannot arrive*, which is exactly what
   `applications/hardware-rendering.md` exists to prevent. It does not
   oblige the app tier to deliver scanout before it delivers a jail.

---
