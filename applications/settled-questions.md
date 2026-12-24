# Settled questions

One part of `APPLICATIONS.md`, which holds the model, premises and
trust boundary and lists every part; read it first.

Questions the maintainer answered whose answers are not already a
section of their own:

| question | answer |
|---|---|
| curated set or open Flathub | **curated, built by recipes** — a Flathub application is a reviewed declaration (`applications/updates.md#flathub-applications`); there is no open repository |
| performance gates | no metric targets yet; use td-vmm for functional checks and real hardware for performance measurements |
| filesystem-grant strictness | **per-package permission config**, Flatseal-shaped |
| microphone | **stub the interface now**, implement later |
| `.desktop` `Exec=` | **worth doing** — the bounded safe subset (`applications/architecture.md`) |
| accessibility | **wanted**, and for a reason that reshapes it: *"especially as it becomes important for ai agents to read the screen"* (`applications/accessibility.md`). Nothing of it is built: `GTK_A11Y=none` holds until the accessibility bus exists |
| `machine-id` | **mint per-app values** |
| timezone | **must be addressed** — the difference between a quirk and a daily irritant. td binds the runtime's own zone at `/etc/localtime`, which glibc reads when `TZ` is unset, so nothing has to be told anything and an app that sets `TZ` still wins (`applications/app-environment.md`) |
| architecture scope | **keep the path to other architectures open**; every UAPI layout here is x86-64-specific and marked so |
