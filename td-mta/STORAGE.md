# td-mta storage

One td-db store holds all durable state: messages, folders, the queue,
accounts, configuration, credentials, certificates and the application log.
[SERVER.md](SERVER.md) says how the services use it, td-mta-schema declares
its tables and statements, and [td-db](../td-db/DESIGN.md) owns transactions,
snapshots and recovery. There is no other database, body directory or local
registry. This document owns what one process keeps for itself: the custody
of a verified message body, and the response scratch directory.

## Verified bodies

An admitted read keeps its original account, store epoch, configuration and
deadline. `VerifiedSource` is granted only after the complete length and
SHA-256 digest of a stored body have been checked, and `PinnedBlob` lends it
to the readers of the message. The pin belongs to the snapshot its message was
found in and retains sticky failures and the deadline; MIME processing cannot
extend that lifetime. Shared MIME code opens no connection and grants no
storage authority.

One read is not verified: an Email/get that selects only headers, of a message
longer than 64 KiB. `PinnedBlob::from_beginning` then reads the body only as
far as the header fields go. It knows the length and digest that the message's
row states, and compares neither with what it reads, since the digest covers
the whole body.

The search index answers a search without a body pin. Its fields are bound
to the digest of the body they were taken from and do not prove that body's
current integrity. A message without fields is read whole and verified,
under the same method work budget.

Passive request and result structures in `store_fs::mutations`
convey no authentication or mutation authority. A change whose answer was
lost must not be reported as made, nor blindly repeated.

## Response scratch

`serve web` takes a private directory with `--scratch`. It holds disposable
files of answers that a device fetches slowly, never authoritative mail. Only
one process uses it.

The safe std filesystem adapter requires an operator-controlled stable
namespace, caller-owned private directories and regular private files with
one hard link. It retains a cooperative lock and checks file identity.
It does not defend against another process with the same filesystem authority
replacing paths. Symlinks, unexpected entries, wrong ownership or permissions
refuse admission. No new syscall or unsafe surface is needed.

`RequestSpool` accepts only LOCK and request-00 through request-31 directories,
each containing at most one response file. Cold cleanup validates the entire
closed namespace before discarding abandoned files. Cleanup permits an
owner-only subset of the normal mode left by a restrictive creation umask.
The process must be quiescent and own the lock before recovery. A live
response retains its file identity and slot until cleanup succeeds; failed
cleanup conservatively retires the slot.

`ResponseCoordinator` consumes a cold empty RequestSpool and owns only its
process-local response-byte ledger. Occupied or retired slots refuse
construction. Response retention preserves the original work and deadline,
reserves the whole file allowance, and accounts for prepaid response output
and auxiliary request indexes. It conveys no durable-mail quota or device
authority.
[ADMISSION.md](ADMISSION.md) owns generic work and retention rules.

Storage workers serialize the short in-memory response-ledger section on its
mutex instead of treating momentary contention as exhausted capacity. No
filesystem, database or peer operation holds that guard; cleanup unlinks before
acquiring it. Admission freshly checks the original deadline after acquisition
and before reserving space. Poisoned accounting refuses; actual quota and cell
exhaustion still refuse without starting a method. This is ordinary worker
mutex waiting, not an interruptible wait or a host-scheduler deadline guarantee.
