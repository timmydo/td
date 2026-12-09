# Accessibility, and AI agents as a first-class consumer

One part of `APPLICATIONS.md`, which holds the model, premises and
trust boundary and lists every part; read it first.

Model-independent, and worth building early; source-building changes
nothing about it.

1. **The a11y bus and registry.** Toolkits discover accessibility by
   calling `org.a11y.Bus.GetAddress` on the session bus, then speak
   AT-SPI on a second bus mediated by a registry daemon. This work sits
   **on top of `td-busd`**. And a **second bus is a second transport**,
   not a policy on the first: AT-SPI's address is handed out by
   `org.a11y.Bus.GetAddress` and the traffic goes somewhere else
   entirely, so this is another listener, another accept path, and
   another set of connections to authenticate. Serving that plus a
   bounded `org.a11y.atspi.Registry` — app registration, event routing,
   and the activation that starts the registry when the first client
   asks — is a `td-busd`-class landing of order 3–8 kloc, after which
   `GTK_A11Y=none` comes off and **Firefox's mature AT-SPI
   implementation lights up**, handing an agent roles, names, values,
   text runs and actions. Two limits: the bus makes accessibility
   *possible*, and an actual consumer — the thing that reads the tree
   and presents it — is still td's to write (item 2 is the near-term
   substitute); and toolkit support is not universal, since Qt and
   Electron applications vary in how completely they implement AT-SPI,
   so what lights up is GTK and Firefox rather than everything. The
   client side ships inside the runtime in both models; only the bus
   side, and the consumer, are td's to build.
2. **A td automation protocol on the private compositor socket**, beside
   `td_portal_manager_v1` and privileged the same way — by path
   visibility. Enumerate toplevels (app id, title, geometry), capture
   (when the planned Screenshot path lands), inject synthetic keyboard and
   pointer events (the compositor owns input), and read td-native text
   directly. This is the 80% an agent needs *today*, since current
   agents work from screenshots plus input injection, and it is a few
   thousand lines on machinery that exists. It is also precisely what
   AT-SPI lacks on Wayland: input injection and trustworthy window
   identity.
3. **Track, do not invent, the ecosystem's next protocol.** GNOME's
   Newton experiment is the maintainer's instinct exactly — applications
   *push* accessibility trees to the compositor over a Wayland protocol
   — built on AccessKit, whose Unix adapter currently speaks AT-SPI.
   Newton is a prototype with an undefined protocol, not a foundation to
   bet on; but it is good evidence the compositor-level instinct is
   right for the future, and td's automation protocol should borrow
   AccessKit's vocabulary so convergence stays possible.

Guard rails for the agent interface, because it is an input-injection
capability by construction: capability-scoped semantic query and action,
explicit human authorization, redaction of password and private nodes,
visible-surface and focus constraints, rate limits and audit events, and
**separate, higher authority for raw pointer and keyboard injection**
than for reading.

---
