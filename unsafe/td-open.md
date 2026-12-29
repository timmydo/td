# `td-open` — one descriptor to the portal

One surface record of `UNSAFE.md`, which holds the rule and the
roster; read it first.

The web package ships td-open for the Firefox handoff. Its paired
mode accepts only HTTP and HTTPS links and never opens a file.

td-open, the `$BROWSER`/`$OPENER` helper the mail and news packages ship
(`applications/updates.md#opening-links-and-attachments`), compiles
td-portal's `td-secret/src/sys.rs` (`unsafe/td-portal.md`) by `#[path]`
to hand one local file to `OpenURI.OpenFile`. It adds no syscall,
ancillary kind or allowance: the module's two scoped allowances are its
own, the crate root `deny`s `unsafe_code`, and td-open's production
source calls exactly one function of it, `send_with_fd`, at one site.
That site is a closure td-open hands to the shared portal request,
`td-busd/src/portal_open.rs` (compiled by `#[path]`, as td-infra also
compiles it for links alone), which invokes it once, for the OpenFile
call's frame, on a connection where it negotiated descriptor passing
with the bus and with the write bounded by the request's deadline. The
shared module reaches no raw surface itself. The descriptor is a `File`
td-open itself opened read-only from the path or `file://` URL it was
given, after checking that it is a regular file, and it is borrowed for
the one `sendmsg`; the frame it starts is OpenFile's, declaring one
descriptor. td-open receives no descriptor, so it makes no receive,
adoption or disposal call; the module's receive path is reachable only
from its own tests. A confinement test in `td-open/src/main.rs` pins the
mount, the `deny`, the one send call site and its one hand-off to the
shared request, the absence of every other module call, of `unsafe`
blocks or functions, of a scoped allow and of `from_raw_fd`, and, in
`portal_open.rs`, the absence of `unsafe`, of any call into the
descriptor module, of `from_raw_fd` and of a scoped allow, with its one
descriptor negotiation and one invocation of the send. Receiving a
descriptor, a second send site or any other use of the module is an
amendment here.
