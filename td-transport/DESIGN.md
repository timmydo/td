# Shared socket transport

`td-transport` supplies the Linux socket, readiness and TLS adapters used
by HTTP, ACME, HTTPS and mail. It depends directly on `td-crypto` for TLS
and `td-calendar` for checked monotonic arithmetic. Callers choose bind
addresses, trusted identities, application policy, admission, worker
counts and deadlines. Loading the library starts no service.

## Progress and time

Each runtime shares one `clock::RuntimeClock` origin. Elapsed milliseconds
are meaningful only within that origin. UTC is a separate sample used
for certificate validity. Clock errors propagate. `TlsClockSource` refuses
negative and unavailable UTC. A deadline can be tightened, never renewed
by a short wait, retry or partial record. `ports::Deadline` maps arithmetic
overflow to the adapter's `Invalid` and converts losslessly to the common
`td_calendar::monotonic::Deadline` used for parser budgets. The shared
adapter `Error` keeps the error categories seen by mail callers. Individual
transports produce only the outcomes of their own operations.

`TcpTransport` and `UnixTransport` take exclusive ownership of ordinary
connected streams. Callers must retain no aliases. One read or write
attempt covers at most 16 KiB. Empty slices, interrupted operations and
would-block report pending. EOF leaves the local write half open. Abort
and terminal failure close the stream and retain the first failure.
TCP sets nonblocking mode and TCP_NODELAY and records the peer address.
The gateway listener supplies the actual peer of each client. `PeerKey`
groups IPv4-mapped addresses with IPv4 and groups native IPv6 peers by
/64.

`TlsIo` owns one transport, one admitted `td_crypto::TlsSession` and two
caller-reserved 18,437-byte record buffers. It retains partial wire
progress across calls and withholds handshake completion until the
outgoing flight drains. A driver uses `begin_turn` and `wire_turn` to
distinguish buffered progress from blocked reads or writes. Refused
construction aborts the connection and returns both buffers. Recovering
buffers after use also aborts the connection. Owners treat old bytes as
uninitialized payload. The calling protocol decides authorization from
the peer evidence and current policy. After a failure of TLS itself
`TlsIo::refusal` gives its fixed reason, for the owner's log.
`refusals::Refusals` bounds such a log: each peer once an hour, 30 a minute,
in a table of 64.

## Readiness and resolution

`Socket::connected` and `TlsIo::socket` lend an opaque readiness token.
The token borrows its socket and exposes no descriptor or stream.
`PollSet` retains at most 113 descriptors including one wake receiver.
Only connected sockets admit writable interest. A notification receiver
lends a poll set and keeps both ends of the private socket pair inside
the adapter. The sole unsafe function, `readiness_sys::ppoll`, is recorded
in [the syscall contract](../unsafe/td-transport.md). Consumers own the
wait deadline and recheck actual I/O on wake.

`resolver::resolve_host` runs the caller's trusted absolute executable
with `--internal-resolve` and a cleared environment. That mode must call
`run_helper_and_exit` directly. A validated hostname travels over stdin.
The helper bounds its lifetime independently. The parent enforces the
original deadline of at most five seconds and reaps the helper. The
private reply holds at most 16 distinct addresses in 1,024 bytes.
Authorizing endpoints and selecting or connecting an address remain
caller responsibilities.

## Qualification

Unit tests exercise TCP and Unix progress, borrowed readiness, absolute
deadlines, helper cancellation and in-memory and loopback TLS. Shared TLS
fixtures live in `tests/support` and compile only in test clients.
`tests/confinement.rs` pins the syscall implementation and its local uses.
Mail and HTTPS keep the source checks for their own readiness clients.
