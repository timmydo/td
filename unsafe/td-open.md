# `td-open` — one descriptor to the portal

One surface record of `UNSAFE.md`, which holds the rule and the
roster; read it first.

td-open, the `$BROWSER`/`$OPENER` helper the mail and news packages ship
(`applications/updates.md#opening-links-and-attachments`), compiles
td-portal's `td-secret/src/sys.rs` (`unsafe/td-portal.md`) by `#[path]`
to hand one local file to `OpenURI.OpenFile`. It adds no syscall,
ancillary kind or allowance: the module's two scoped allowances are its
own, the crate root `deny`s `unsafe_code`, and td-open's production
source calls exactly one function of it, `send_with_fd`, once. The
descriptor is a `File` td-open itself opened read-only from the path or
`file://` URL it was given, after checking that it is a regular file,
and it is borrowed for the one `sendmsg`; the frame it starts is
OpenFile's, declaring one descriptor, on a connection that negotiated
descriptor passing with the bus. td-open receives no descriptor, so it
makes no receive, adoption or disposal call; the module's receive path
is reachable only from its own tests. A confinement test in
`td-open/src/main.rs` pins the mount, the `deny`, the one send call
site, and the absence of every other module call, of `unsafe` blocks or
functions, of a scoped allow and of `from_raw_fd`. Receiving a
descriptor, a second send site or any other use of the module is an
amendment here.
