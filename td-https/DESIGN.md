# td-https

Run one HTTP/1.1 application per hostname. The gateway uses
`td-transport` for TLS I/O, socket readiness and resolution, `td-http`
for request framing and `td-acme` for certificate orders and HTTP-01.
It owns the certificate checkpoint, router, connection limits and
SCGI policy. Its dependency graph includes neither mail nor the
applications it serves. The binary runs on td or another Linux
distribution with the appropriate loader and libc.

## Application profiles

Each process serves one Unix socket using a profile fixed at startup.
The caller selects one of three `Application` constructors or the
corresponding command line option. Client request fields cannot switch
profiles or choose another socket.

| Constructor | Option | Contract |
| --- | --- | --- |
| `public` | default | Public requests without browser credentials |
| `git` | `--git-protocol` | Public requests with Git protocol negotiation |
| `session` | `--session-cookie NAME` | Root-only forms, browser origin metadata and one named cookie |

`td-http-model` also compiles the gateway's profile checks, body limits
and SCGI field selection. The gateway owns buffering and transport.

Send one SCGI/1 netstring per connection with decimal `CONTENT_LENGTH`
first, then `SCGI=1`, `REQUEST_METHOD`, `PATH_INFO`, `QUERY_STRING` and
`CONTENT_TYPE`. Bound the field block to 32 KiB. Never forward
Authorization, proxy headers or a claimed identity.

Both public profiles add `HTTP_CONTENT_ENCODING`. Only the Git profile
adds `HTTP_GIT_PROTOCOL`. Absent values are empty strings. Cookies,
Origin and Fetch Metadata stay out of both profiles.

The session profile accepts only the root path, the exact configured
authority with optional `:443` and bodies up to 1024 bytes without
chunking, content coding or Git protocol fields. GET takes no body.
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
used below.

```sh
cargo build --locked --offline --release --manifest-path td-https/Cargo.toml --bin td-https
cargo build --locked --offline --release --manifest-path td-forge/Cargo.toml
```

Run `td-https --check HOST EMAIL DIRECTORY_URL` to validate the ACME
configuration offline. This reads no checkpoint, opens no listeners,
and neither requests a certificate nor accepts any terms.

Install the binaries under a supervisor. The commands below assume
they are on the service PATH. The [td forge server image](../td-forge/OPERATOR.md#enable-https-on-the-forge-disk)
ships both binaries and can supervise each origin separately. A
separate Linux front end can run both public processes against a
read-only copy of the published snapshot. Never expose a private
repository, the scheduler or the operator's SSH keys to either process.

Use a dedicated service identity without root privileges. Give the
handler only the public snapshot and a writable runtime directory.
Give the gateway its private persistent state directory and access
to the socket. Use a stable trusted mount namespace with procfs,
a directory for each purpose owned by the service account with mode
0700, and an absolute socket path at most 107 bytes long. Keep the
certificate directory outside the handler's view. For separate local
accounts, make the socket directory mode 2710 with the gateway's
dedicated group. A [group-readable snapshot](../td-forge/OPERATOR.md#set-up-the-store-once)
uses the handler's own group. Use separate mount and process
namespaces where the same numeric UID is mapped into both.
Restart both processes after boot. The socket directory may be ephemeral.

1. Configure a single lowercase public DNS name pointing to the gateway.
   Route TCP 80 to its HTTP-01 listener and TCP 443 to its TLS listener.
   For the example below forward to ports 8080 and 8443 respectively.
   Route every published address, including IPv6 if advertised. Keep
   the original HTTP Host and TLS server name. Builders connect outbound
   over SSH and need no public names or listeners.
2. Allow outbound DNS and HTTPS for the CA. Provide a correct system
   clock, working entropy, and a resolver environment. td-https invokes
   its own bounded resolver helper for CA connections.
3. Start the persistent application. For the forge, publish an
   [independent public snapshot](../td-forge/OPERATOR.md#publish-a-public-snapshot)
   first. The hostname root serves the browser and is the Git clone URL.

```sh
td-forge public-scgi /srv/forge/public /run/forge-public
```

4. Choose a compatible public ACME directory and a contact address.
   Read and accept that issuer's terms before passing `--accept-terms`.
   Rehearse with the issuer's staging directory and a separate state
   directory first. A staging certificate will not normally be trusted
   by clients. For production set `directory` to the production HTTPS URL.

```sh
td-https forge.example.org operator@example.org "$directory" \
    /var/lib/td-https/account /run/forge-public/public.sock \
    0.0.0.0:8080 0.0.0.0:8443 --accept-terms --git-protocol
```

5. Monitor the service log, certificate expiry and a trusted client
   fetch. The first TLS connections close until the CA issues the
   certificate. Port 80 answers challenges only. Once issued, open
   `https://forge.example.org/` and run the following on a client.

```sh
git -c protocol.version=2 ls-remote https://forge.example.org/
git -c protocol.version=2 clone --bare https://forge.example.org/ check.git
git -C check.git fsck --strict
```

## Private review deployment

Use another hostname such as `review.example.org`. Use the
[shared address router](#shared-address) below or give the private
gateway its own address. In the latter case forward that address's
ports 80 and 443 to private gateway ports 8081 and 8444.
Give it a separate service identity, checkpoint directory and
listener pair. Authenticate the browser in the [review handler](../td-forge/DESIGN.md#paired-private-review).
It needs the operator database role. The private gateway sees private
traffic including the session cookie and is trusted for the integrity of
the browser session. Keep it separate from the public service, repository,
SSH identities and pairing control socket.

Create `/run/td-review` owned by the handler with mode 2710 and group
restricted to its private gateway. The setgid bit assigns that group to
the handler socket. Recreate the directory at boot. Start the handler
with the correct private TD_FORGE_RUN. Accept each issuer's terms before
starting its gateway.

```sh
td-forge review-scgi /srv/forge/private review.example.org alex /run/td-review
td-https review.example.org operator@example.org "$directory" \
    /var/lib/td-review-https/account /run/td-review/review.sock \
    0.0.0.0:8081 0.0.0.0:8444 --accept-terms --session-cookie __Host-td-review
```

Open the private HTTPS origin on the standard port and follow the
[pairing instructions](../td-forge/OPERATOR.md#pair-a-browser-over-ssh).
Both gateways can run on one machine with distinct port mappings. The
gateways do not select an application from the request. Never reuse
the private hostname or route its traffic to a public service.

## Shared address

Point both names to the same address and forward TCP 80 and 443 to
the router's 8080 and 8443. Preserve Host and SNI. Keep the handlers
as above. Use a third unprivileged service account for the router.
Each gateway needs its own empty runtime directory, mode 2710, owned
by that gateway with the router's dedicated group. Recreate them on
boot under root-owned directories without group or world write access.
Keep each absolute path plus `/http.sock` within 107 bytes. The gateway
locks its runtime directory and publishes `http.sock` and `tls.sock`
with mode 0660. A private same-UID fixture may instead use a 0700
directory and gets 0600 sockets.

Run each command as the corresponding service account. Use the same
CA terms and checkpoint requirements as for direct binding.

```sh
td-https forge.example.org operator@example.org "$directory" \
    /var/lib/td-https/account /run/forge-public/public.sock \
    --routed /run/forge-ingress 443 --accept-terms --git-protocol
td-https review.example.org operator@example.org "$directory" \
    /var/lib/td-review-https/account /run/td-review/review.sock \
    --routed /run/review-ingress 443 --accept-terms --session-cookie __Host-td-review
td-https --route 0.0.0.0:8080 0.0.0.0:8443 \
    forge.example.org /run/forge-ingress review.example.org /run/review-ingress
```

On a [forge disk](../td-forge/OPERATOR.md#enable-https-on-the-forge-disk)
with direct listeners, `--route-stdio` replaces `--route HTTP_BIND
HTTPS_BIND`. The trusted launcher supplies TCP listeners on stdin
and stdout. The unprivileged router checks for local addresses
`0.0.0.0:80` and `0.0.0.0:443` in that order. It writes diagnostics
to stderr and starts no child process. Neither gateway inherits the
listeners.

The argument after each runtime directory in `--routed` is the client
HTTPS port for Host validation. Use 443 for private review. The router
can reach only the gateway sockets. Keep ACME accounts, certificate
keys and SCGI sockets inaccessible to it. Trust it with traffic
delivery and both HTTP-01 validations. Anyone who controls the challenge
port could authorize new certificates. TLS terminates at the gateways.
Each checks SNI and the decrypted Host independently.

HTTP-01 has eight slots, two per source prefix and at most one per
name and prefix. Headers have a 4096-byte limit. The deadline is
five seconds. TLS routing admits eight pending
ClientHellos, four per prefix, with five seconds and 68 KiB including
record framing. Route only an explicit matching DNS name. Reject unknown
or malformed names without a fallback. Forward the original bytes.
Each origin has a further eight independent TLS slots, four per prefix.
The router enforces these limits on actual peers before local forwarding.
No client address or identity is asserted to a gateway. Local sockets
allow four concurrent dials per origin, eight total, including helpers
still blocked after a caller times out. Each TLS
relay buffers 16 KiB per direction with a 40-second idle and 610-second
total limit. Shared listener or router failure affects both origins.
Losing one gateway never reroutes its traffic to the other.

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

## Connection limits and responses

`td-http-model` checks routing name selection, per-peer slot accounting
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
headers to 32 KiB. For the public profiles, Host can include port 443
or the bound port. Limit their bodies to 16 MiB and total body framing
to 17 MiB. Decode chunking before forwarding. Content coding is left
to the application.

Use only a trusted handler that returns a CGI Status line first,
ordinary CRLF headers and a raw body.
The gateway supplies connection closure and streams the body. Handler
socket reads and writes have 30-second inactivity limits. Monitor the
listener and bound resource use under the supervisor. Several sources can
still occupy the entire pool. There is no HTTP keepalive.
Keep private review on its separate authenticated origin.
