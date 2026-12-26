# ACME certificate orders

`td-acme` owns protocol messages, account and order state, retries,
certificate checks and the HTTP-01 responder. It uses `td-crypto` for
keys and signatures and `td-http` for single-origin HTTPS. It has no
database, service identity, command line or certificate installation
policy. [Mail](../td-mta/ACME.md) and the [standalone HTTPS gateway](../td-https/DESIGN.md)
choose their own checkpoint and publication mechanisms.

## Caller responsibilities

Validate the directory, contact and configured names. The ASCII mailbox
key helper uses caller storage and preserves local-part case. Settings
identity covers the directory, contact and sorted names. The operator
chooses the CA, trust roots and acceptance of terms.

Treat serialized state as private key material. Persist checkpoints
before external effects. Restore the matching challenge on restart.
Supply a clock and drive `order::advance` through its retry deadlines.
Publish a verified certificate and its matching key together. Keep the
current identity usable during renewal and retry while valid.

An error from `advance` is counted with `State::failed`, which sets the
next attempt. An order that the authority refused or forgot is given up
as such an error, and the next one is ordered with a new key after the
delay. An account that the authority forgot is registered again first. A
new order whose answer was lost is not repeated for a day.

## HTTP-01

`challenge::serve` accepts a dedicated TCP listener.
Answer only for the current host and token before expiry. Bound the
peer set to eight slots with a five-second lifetime each. Poll the
listener, occupied slots and private stop receiver together. Keep
challenge ownership separate from ordinary requests and stop the
responder through its control handle.

The [local issuer fixture](../td-https/tests/acme_protocol.rs) exercises
the shared client and responder, including checkpoint recovery,
multi-name authorization and renewal without a public CA.
