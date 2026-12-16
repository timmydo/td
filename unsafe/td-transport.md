# td-transport socket readiness

[UNSAFE.md](../UNSAFE.md) owns the rule and roster.

The library denies `unsafe_code`. Its sole exception is scoped to the
private function `readiness_sys::ppoll`. It invokes Linux `ppoll` with
syscall 271 on x86-64 and 73 on aarch64. Other targets fail to compile.
Each eight-byte C-layout pollfd holds a transparent `BorrowedFd` and two
16-bit event fields. Compile-time assertions pin size and alignment.

The only inputs are a mutable slice of initialized records and a mutable
two-i64 timespec. Every descriptor stays borrowed through the call. The
syscall receives the slice length, a null signal mask and mask size eight.
The kernel sets revents and may update the timeout. It neither adopts the
descriptors nor retains pointers. The wait loop recomputes remaining
monotonic time after EINTR, rejects POLLNVAL and reports hangup and error
as readiness for the next I/O attempt.

A wait set has at most 113 entries including one Unix wake receiver.
TCP and Unix listeners allow readable interest. Only connected streams
can request writable interest. Their opaque tokens retain the socket
borrow. A single-socket wait uses one TCP or Unix stream and no wake
receiver. Notification senders stay private and the receiver lends a
wait set bound to its own socket.

Mail fits one wake receiver, 16 listeners and 96 slots, comprising 64
ordinary HTTPS connections and 32 event streams. Direct SMTP uses at most
64 connected TCP sockets. ACME HTTP-01 fits one stop receiver, one
listener and eight connected sockets. Gateway accept workers wait on a
private receiver and one shared listener for up to a second. Direct
traffic uses TCP and routed traffic uses Unix sockets. A router accepts
on TCP and relays with one private receiver and at most one stream of
each type. Gateway TLS and router prefix waits use slices of at most
250 ms.

`td-transport/tests/confinement.rs` scans the crate and pins the full
syscall source, scoped allowance, local readiness users and private wake
pair. `td-mta/tests/allocation_confinement.rs` and
`td-https/tests/readiness_clients.rs` pin the corresponding application
wait sets and their socket sources.
