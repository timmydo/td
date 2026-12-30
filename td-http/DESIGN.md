# HTTP/1.1 framing and client

`td-http` is a library. It owns byte framing, endpoint syntax and
single-origin HTTPS exchanges. Listeners, credentials, routing and
decisions about which headers to forward belong to callers.

The `td-http-model` library mounts the same endpoint, DNS and request
framing sources as the isolated HTTP build. The host maps URI component
errors to the transport vocabulary. Its production checks enforce the no_std
boundary without pulling sockets or the TLS provider into the model.

## Inbound messages

`http_request::HeadReader` consumes fragments in caller storage. Honor
the consumed count, including when a read crosses a message boundary.
The head is limited to 32 KiB, 100 headers and 8 KiB per line. Reject
ambiguous framing. The default parser refuses request content coding.
`HeadReader::gateway` admits additional fields for a gateway to validate
against its selected [application profile](../td-https/DESIGN.md).
Parsing Host, Origin, cookies or an absolute URI grants no authority.
Keep borrowed request fields out of diagnostics.

The body decoder advances within caller storage and the declared size
limit. Framing errors, capacity refusal or premature EOF invalidate
the exchange. Applications commit effects only after complete framing.

## Outbound messages

`config::endpoint::HttpsUri` borrows up to 4096 ASCII bytes. The DNS
profile caps configured names at 243 bytes, leaving space for derived
certificate names up to 253 bytes. Preserve URL spelling when signing.
Compare origins by DNS case folding and effective port. Supply a slash
for an empty path and preserve the query and escapes verbatim.

The model validates outbound requests before connection and renders each
request head into caller storage. A short buffer fails before transmission.

The caller supplies the trusted origin, trust store, absolute deadline,
resolver helper executable and response sink. The helper must implement
[the transport resolver protocol](../td-transport/DESIGN.md).
The model uses td-h1 for HTTP/1.x status lines and final body framing.
It rejects informational responses, non-UTF-8 status lines, repeated
lengths, conflicting length and transfer coding, and transfer coding
on HTTP/1.0. It rules out reuse for implicit or absent bodies. Streamed output remains provisional until success. The success-only API
rejects non-200 status before invoking the sink. Connection reuse is
explicit and sequential with a single retained connection, at most
32 requests, four seconds idle and 60 seconds total per connection.
Any other exchange has a connection of its own and 60 seconds, or the
caller's deadline if that is nearer. A long exchange has the caller's
deadline alone, for a body that a slow line takes longer for. Whatever
the deadline, a peer that sends nothing for 60 seconds while it is waited
for, or takes nothing of the request for as long, ends the exchange.
An error discards the connection. Callers decide whether a request is
safe to repeat.

Tests cover fragmented requests, strict framing, URI and buffer bounds,
status handling and reuse against a local TLS peer.
