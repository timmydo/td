# td-https

Run one HTTP/1.1 application per hostname. The gateway uses
`td-transport` for TLS I/O, socket readiness and resolution, `td-http`
for request framing and `td-acme` for certificate orders and HTTP-01.
It owns the certificate checkpoint, connection limits and
SCGI policy. Its dependency graph includes neither mail nor the
applications it serves. The binary runs on td or another Linux
distribution with the appropriate loader and libc.

## Application profiles

Each process serves one Unix socket using a profile fixed at startup.
The caller selects one of two `Application` constructors or the
corresponding command line option. Client request fields cannot switch
profiles or choose another socket.

| Constructor | Option | Contract |
| --- | --- | --- |
| `public` | default | Public requests without browser credentials |
| `session` | `--session-cookie NAME` | Forms at two fixed paths, browser origin metadata and one named cookie |

`td-http-model` also compiles the gateway's profile checks, body limits
and SCGI field selection. The gateway owns buffering and transport.

Send one SCGI/1 netstring per connection with decimal `CONTENT_LENGTH`
first, then `SCGI=1`, `REQUEST_METHOD`, `PATH_INFO`, `QUERY_STRING` and
`CONTENT_TYPE`. Bound the field block to 32 KiB. Never forward
Authorization, proxy headers or a claimed identity.

The public profile adds `HTTP_CONTENT_ENCODING`, an empty string when
absent. Cookies, Origin, Fetch Metadata and Git protocol fields stay
out of it.

The session profile accepts only two paths, `/` and `/issue`, and the
exact configured authority with optional `:443`, without chunking,
content coding or Git protocol fields. `/` takes GET, which has no body,
and POST with up to 1024 bytes. `/issue` takes only POST, with up to
385 KiB, for a form that carries a list or a text of up to 64 KiB, each byte
of which a browser may send as six.
Send `HTTPS=on`, `HTTP_HOST`, `HTTP_COOKIE`, `HTTP_ORIGIN` and, if
present, `HTTP_SEC_FETCH_SITE`. Require a cookie name of at most 64
bytes starting with `__Host-` and followed by one or more ASCII
letters, digits, underscores or hyphens. Preserve only the matching
name and value. Missing cookie or Origin fields yield empty strings.
Reject ambiguous cookies and metadata. The trusted application
authenticates the session and validates form requests before acting.
Use a dedicated hostname and service identity for this profile.

## Deployment

Build from a trusted checkout with the locked dependency sources
available locally. The second command builds the example application
used below, the forge's [review handler](../td-forge/DESIGN.md#paired-private-review).

```sh
cargo build --locked --offline --release --manifest-path td-https/Cargo.toml --bin td-https
cargo build --locked --offline --release --manifest-path td-forge/Cargo.toml
```

Run `td-https --check HOST EMAIL DIRECTORY_URL` to validate the ACME
configuration offline. This reads no checkpoint, opens no listeners,
and neither requests a certificate nor accepts any terms.

Install the binaries under a supervisor. The commands below assume
they are on the service PATH. The [td forge server image](../td-forge/OPERATOR.md#enable-https-on-the-forge-disk)
ships both binaries and supervises the review origin. Never expose
the scheduler, publisher credentials or the operator's SSH keys to
either process.

Use dedicated service identities without root privileges. The review
handler needs the operator's private repository, the operator
database role and a writable runtime directory. Give the gateway its
private persistent state directory and access to the socket. Use a
stable trusted mount namespace with procfs, a directory for each
purpose owned by its service account with mode 0700, and an absolute
socket path at most 107 bytes long. Keep the certificate directory
outside the handler's view. For separate local accounts, make the
socket directory mode 2710 with the gateway's dedicated group. The
setgid bit assigns that group to the handler socket. Use separate
mount and process namespaces where the same numeric UID is mapped
into both. Restart both processes after boot. The socket directory
may be ephemeral.

The gateway sees private traffic including the session cookie and is
trusted for the integrity of the browser session. Keep it separate
from the repository, SSH identities and pairing control socket.

1. Configure a single lowercase public DNS name such as
   `review.example.org` pointing to the gateway. Route TCP 80 to its
   HTTP-01 listener and TCP 443 to its TLS listener. For the example
   below forward to ports 8081 and 8444 respectively. Route every
   published address, including IPv6 if advertised. Keep the original
   HTTP Host and TLS server name. Builders connect outbound over SSH
   and need no public names or listeners.
2. Allow outbound DNS and HTTPS for the CA. Provide a correct system
   clock, working entropy, and a resolver environment. td-https invokes
   its own bounded resolver helper for CA connections.
3. Create `/run/td-review` owned by the handler with mode 2710 and
   group restricted to the gateway. Recreate it at boot. Start the
   handler with the correct private TD_FORGE_RUN.

```sh
td-forge review-scgi /srv/forge/private review.example.org alex /run/td-review
```

4. Choose a compatible public ACME directory and a contact address.
   Read and accept that issuer's terms before passing `--accept-terms`.
   Rehearse with the issuer's staging directory and a separate state
   directory first. A staging certificate will not normally be trusted
   by clients. For production set `directory` to the production HTTPS URL.

```sh
td-https review.example.org operator@example.org "$directory" \
    /var/lib/td-review-https/account /run/td-review/review.sock \
    0.0.0.0:8081 0.0.0.0:8444 --accept-terms --session-cookie __Host-td-review
```

5. Monitor the service log and certificate expiry. The first TLS
   connections close until the CA issues the certificate. Port 80
   answers challenges only. Once issued, open the origin on the
   standard port and follow the
   [pairing instructions](../td-forge/OPERATOR.md#pair-a-browser-over-ssh).

The gateway does not select an application from the request. Never
reuse the review hostname for another application.

## Inherited listeners

`--inherited` replaces `HTTP_BIND HTTPS_BIND`. A trusted launcher
binds the ports and supplies the TCP listeners on stdin for HTTP-01
and stdout for TLS. The gateway requires local addresses
`0.0.0.0:80` and `0.0.0.0:443` in that order, so it needs no
capability to bind them. It writes diagnostics to stderr. On a
[forge disk](../td-forge/OPERATOR.md#enable-https-on-the-forge-disk)
with direct listeners, a fixed root launcher supplies them to the
review gateway through the service identity switch.

## Certificate lifecycle

The gateway holds an exclusive lock on the checkpoint's parent. A
single 0600 file stores a 32-byte settings identity followed by three
length-prefixed fields. Lengths are big-endian u32 values. The fields
hold the resumable ACME state (32 KiB), active PEM chain (64 KiB) and
active PEM key (4 KiB), each bounded at the stated maximum. The active
pair is empty until first publication. Treat this file and its backups
as secrets. Restore a complete file with the service stopped. Do not
share it between instances. Changing the directory URL, contact or name
requires a separate checkpoint.

Use `td-acme` for order progression, certificate checks,
retry delays and renewal scheduling around mid-lifetime. Checkpoint
before answering the challenge. Restore any pending challenge at
startup and refresh it every 30 seconds during long retry delays.
Save the new chain, matching key and
retired order together by atomic replacement. A failed CA exchange
retains the last published pair and retries with backoff. A persistence
failure stops the manager so a restart reads the durable outcome.
Existing connections retain their admitted configuration during a
rotation. Admit new connections only inside the certificate's validity
interval, with exact name selection. No private CA switch is exposed.

A published pair that the TLS stack refuses for anything but its dates is
as none, and the log says why. At startup another is ordered at once. One
that was just issued waits a day before the next order, over a restart too,
so a CA whose certificates are refused is not asked again and again.

## Connection limits and responses

`td-http-model` checks per-peer slot accounting
and the same SCGI response parser as the gateway. The
adapter owns the buffer, reads and deadline. The parser inspects only the
head, including delimiters that straddle reads.

The listener has eight workers with a ten-second handshake deadline,
a thirty-second request read limit, thirty seconds per TLS write or
flush and a ten-minute TLS session limit. Each gateway caps simultaneous
connections at four per IPv4 address or IPv6 /64, counting mapped IPv4
addresses in the IPv4 bucket. Excess connections close before the TLS
handshake. Clients behind a shared address share that limit.
Each connection handles one request. Require HTTP/1.1, matching SNI
and Host, origin-form GET or POST and unambiguous framing. Bound
headers to 32 KiB. For the public profile, Host can include port 443
or the bound port. Limit their bodies to 16 MiB and total body framing
to 17 MiB. Decode chunking before forwarding. Content coding is left
to the application.

Use only a trusted handler that returns a CGI Status line first,
ordinary CRLF headers and a raw body.
The gateway supplies connection closure and streams the body. Handler
socket reads and writes have 30-second inactivity limits, and the
complete response head must arrive within 30 seconds. A handler that
cannot be reached, sends no complete head in time, closes first or
sends an invalid or oversized head yields an empty 502, and the
gateway writes one stderr line saying which. A request the client
fails to deliver also ends in an empty 502, unlogged, since the
handler was never reached. Monitor the
listener and bound resource use under the supervisor. Several sources can
still occupy the entire pool. There is no HTTP keepalive.
Keep private review on its separate authenticated origin.

A handshake the gateway or its peer refuses writes one stderr line with the
peer's address and a fixed reason. A peer, for IPv6 its /64, is named once
an hour and at most 30 peers in a minute; the next line has the number left
out. A connection cut or timed out before that writes none.
