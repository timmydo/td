# Native certificate issuance and renewal

[td-https](../td-https/DESIGN.md) uses the same protocol engine and
HTTP-01 responder with a local checkpoint for each SCGI origin. This
document is about the mail server's use of them;
[SERVER.md](SERVER.md), "Certificates", says what the operator sees of it.

`td-mta serve acme` is the one worker that gets and renews certificates: the
server's own, for the one host name of the machine, and one for each host that
serves an MTA-STS policy. It uses td's own protocol engine and
crypto provider; no shell or other program takes part. It takes the listener
on port 80 from its launcher and answers only HTTP-01 challenges on it. DNS-01,
wildcard identifiers, external account binding, private CA directories and
distributed HTTP-01 routing are not supported.

The worker begins once the operator has accepted the authority's terms with
`accept-terms`. That command, in the role of the owner, makes the certificate's
state in the store, with a key for the account at the authority and one for the
certificate. The schema lets nobody else make one. It also selects the current
configuration again, so that the services may read the certificate. The worker
goes on from that state. What to ask for, and whom, it takes from the machine's
settings, not from the configuration in the store. A policy host's state names
the host itself: every command that selects a configuration makes the states of
its policies and forgets those that no policy needs, in the same transaction.
The worker's role may list the states' names and never reads the
configuration. All states use one account at the authority, also after the
machine's name changed. There is no self-signed
fallback: the receiver and the web service wait until there is a certificate.

`status` reports the certificate's remaining days and how many attempts failed
since the last that succeeded.
No private key, order URL or challenge token is printed or logged, nor any
text of the authority. The
worker ends in order on SIGTERM after its bounded active
step and closes the challenge listener.

### Several certificates

Each round is one attempt for the server's own certificate. Only when that one
has nothing due, or has just ended in a certificate or a failure, one attempt
for a policy host follows, each in its turn. Every order keeps its own answer on
port 80 until its lease ends, under its own host, so orders that are under way
at once do not disturb each other. What the worker says of itself and what it
logs is about the server's own certificate; a policy host's failures are counted
in its state, and `status` shows them there.

## Bounds and recovery

The store keeps at most sixteen states: the server's own and those of fifteen
policy hosts. Accepting the terms for another name, contact or authority
forgets the server's certificate before. A state has at most 32 KiB of
private pending state, 64 KiB of active chain and 1 KiB of active key. The
pending state
includes account and certificate keys, account/order URLs, one current challenge,
retry time, issuance-attempt time and certificate expiry.

The worker claims the state before each step, with an increasing revision,
and a save under another revision is refused.
Each network step is capped at 100 seconds, with per-exchange 15-second caps
and shorter DNS/connect caps. The worker holds no connection to the store
during network I/O. A stale worker cannot save or select a pair.
Account registration reuses the stored account key. Interrupted orders reuse
the stored certificate key and URL. An uncertain newOrder response, before its
URL is retained, permits no new order for a day; it can leave an orphan order
at the CA but cannot cause a rapid issuance loop.

### One attempt

The worker goes on by attempts, each at most one step of the order.

- An attempt begins with one look at the store: the store's epoch, the saved
  state with its revision, and the store's time. If the next step is not due
  yet, it ends there.
- It belongs to that store. Everything it writes names the epoch: the claim,
  each state saved before the authority is asked, the certificate, and how it
  failed. If the store was replaced by a restored one meanwhile, the first of
  these is refused and the attempt ends as a conflict, whatever the authority
  answered. It leaves nothing in the new store, also not in its log, and the
  next attempt begins with what that one holds.
- In its own store, what is saved counts and never what the worker meant to
  save. After an error it reads the state again. If there is a newer
  certificate, the attempt succeeded and only the answer was lost. Otherwise
  it claims the state it finds, adds the failure and saves when the next
  attempt is due.
- It reports what it did: nothing, a step, a certificate, or a failure that is
  saved. If the store took none of these, it reports the store's error and is
  due again.

How the certificate stands is not part of that report and is not remembered.
After each attempt the worker reads the state once more and says what follows
from it alone, by one function of what is stored and the store's time:

| Stored | `status` says of `acme` |
| --- | --- |
| no state: nobody has accepted the terms | `waiting-for-terms` |
| failures since the last certificate | `certificate-failed` |
| no failure, and a certificate that has not expired | `ready` |
| no failure, and none or one that has expired | `waiting-for-certificate` |

A retry that goes well so far changes nothing in this: `certificate-failed`
stays until there is a certificate. If the store cannot be read, or did not
take what an attempt came to, the worker says `waiting-for-store`, and under a
clock that is wrong `waiting-for-time`. The second read is one more small one
every five seconds.

## Protocol and publication

CA endpoints must remain on the configured HTTPS origin, preserving their
exact URL spelling in signed requests. Redirects are refused. Responses have
16 KiB header, 64 KiB decoded-body and 128 KiB total-wire ceilings. Framing
supports Content-Length, simple chunked encoding and authenticated TLS EOF;
ambiguous lengths, encodings and duplicate critical headers are refused.
HTTP-01 serves eight concurrent requests with a 4 KiB request limit and a
five-second connection lifetime. Each peer occupies at most one slot. When
all eight are occupied, a different peer can replace the oldest connection idle
for at least a second. The responder waits for socket readiness, the earliest
connection deadline or a shutdown signal. After a temporary accept failure,
including descriptor exhaustion, it delays the next accept for ten milliseconds
while continuing to serve admitted connections. It returns only the exact current
host/token authorization while the local lease cache remains fresh. Multiple
names are authorized sequentially; an answer remains available until its
authorization is valid.

Before publication, the provider validates key/chain consistency, validity and
exact DNS SAN identifiers. This local identity check is not an independent
public-root proof; the certificate comes from the authenticated configured CA.
The active chain, key, generation and pending state change in one fenced update.
A reader pins the entire pair once per certificate profile, so concurrent
renewal cannot mix a new chain with an old key.

Renewal starts around half of the actual certificate lifetime, with stable
jitter up to five percent of that lifetime. Failures use persisted exponential
backoff up to six hours; CA retry instructions are bounded to one day. A failed
renewal preserves the active pair. A delayed completed order is published while
still valid and scheduled for immediate renewal if already due; an expired
completed order is retired so a new order can proceed. Expired certificates do not authorize new
protected mail service.

The receiver and the web service look for a newer certificate every thirty
seconds. When there is one, a service ends its work as it does for a newer
configuration, checks identity, key, validity and hostname of the new pair as
at its start, and begins again with it. The listening socket stays open
meanwhile, so a sender or a device waits or connects again. If the new pair
does not pass, the service says so and waits, and looks again every few
seconds.

## Qualification

The offline protocol fixture exercises badNonce, exact request signing inputs,
HTTP-01 publication before acknowledgment, finalization, certificate validation,
restart at every retained checkpoint and uncertain newOrder pacing. A local CA
fixture runs the complete issuance flow over verified TLS and fetches the actual
HTTP-01 endpoint. Recovery fixtures cover uncertain publication, delayed
authorization across multiple names and late retrieval of completed orders.
Live staging/public-CA acceptance is deployment validation, not part of the gate.
