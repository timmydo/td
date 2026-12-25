# td-net infra

[td-infra](../td-infra/DESIGN.md) owns the profile, request bodies and
decision to change provider state. Its trusted operator can use this
transport for one request at a time.

```text
td-net infra gcp TOKEN_FILE GET URL
td-net infra gcp TOKEN_FILE POST URL
td-net infra gcp TOKEN_FILE UPLOAD URL ARCHIVE_FILE
td-net infra cloudflare TOKEN_FILE GET URL
td-net infra cloudflare TOKEN_FILE POST URL
```

Give the applet an owned private regular file containing one short-lived
bearer token, at most 8192 bytes plus an optional LF. Keep each provider's
file separate. Match the file to the provider explicitly. The transport
checks the destination and syntax. The caller is responsible for selecting
the credentials, the project or zone, the archive and the JSON contents.
Anyone with access to the token can exercise its full provider grants.
Do not expose these files or the operator account to builds.

The transport uses td-net's public TLS roots and sends one direct request
with no proxy, redirect following or retries. The literal HTTPS URLs must
match the forms produced by td-infra.

* Compute permits individual reads and collection inserts for global
  images, networks, firewalls and snapshots, regional addresses and
  subnetworks, and zonal instances and disks. Individual operations can
  be read at each scope. For daily snapshots the helper also permits
  named reads and collection inserts for regional resource policies
  and POST to a named zonal disk's addResourcePolicies method, and one
  list: the project's 100 newest snapshots, with a fixed order and field
  selection.
* Preflight can read a Compute zone and individual machine types. It
  permits POST to a project's testIamPermissions method and GET to
  the staging bucket's testPermissions method with the exact pair
  of storage object permissions.
* Cloudflare permits a zone read, an exact-name DNS lookup with five
  results per page, and DNS record creation.
* Cloud Storage permits a metadata GET for one `IMAGE.tar.gz` with
  the exact selection of bucket, name, generation, size, CRC32C and
  content encoding. No object downloads are allowed. Upload uses a media POST with
  `ifGenerationMatch=0`. The basename must match the object name
  `IMAGE.tar.gz`. The archive must have the same file protections as
  the token, including a single link. The transport streams its declared
  size from one shared-locked descriptor. It checks file version before
  accepting the response and compares the returned bucket, name and
  size. Keep the input unchanged until the command completes. A failed
  upload may already have created the object.

Ordinary POST reads one compact JSON object of at most 2048 bytes from
stdin, optionally followed by LF, then EOF. GET and UPLOAD ignore stdin.
On success stdout is one JSON line of at most 65536 bytes including LF,
for example `{"status":200,"body":{"status":"RUNNING"}}`. The complete
line admits 32 levels of containers and 4096 tokens, counting each key
and each value including containers once. Keep these
responses private. Provider resources may contain sensitive metadata.
Only a Compute GET returning HTTP 404 with error code 404 and one
`notFound` reason yields `{"status":404,"body":{}}`.

On failure the applet exits nonzero with a fixed diagnostic on stderr.
Discard stdout on failure. Reinspect state before retrying a mutation.

## Certificate checks

`td-net infra certificate HOST DAYS` is a separate credential-free
operation. It accepts a DNS name and a warning horizon of 1 to 365
days. It opens TLS on port 443, checks the server identity now and
revalidates the presented chain at that horizon against the same roots.
It writes a JSON receipt on success, including `valid:false` for a chain
that fails future verification. It sends no HTTP request. Only check
operator-selected hosts. This is an outbound connection to the named
destination, outside the provider endpoint list above.

## Google sign-in

Only the trusted operator should use the following two actions, over
private pipes. Never log either stream or pass secrets as arguments.
Both refuse terminal stdin or stdout. Each consumes one compact JSON
object up to 16384 bytes plus optional LF, followed by EOF. Both use
the same direct TLS client as the infrastructure driver, with a
45-second exchange deadline. The remote response must be HTTP 200
with a delimited JSON object of at most 16384 bytes. A successful
receipt is one JSON line. Discard it on nonzero exit.

* `td-net infra google exchange` performs the
  [desktop authorization code exchange](https://developers.google.com/identity/protocols/oauth2/native-app)
  at `https://oauth2.googleapis.com/token`. Supply only `client_id`,
  `client_secret`, the URL-decoded `code`, `code_verifier` and numeric
  loopback `port` (1024–65535). The client ID is up to 256 bytes with
  an ASCII alphanumeric, hyphen or underscore stem followed by
  `.apps.googleusercontent.com`. The client secret (1–512 bytes) and
  PKCE verifier (43–128 bytes) use ASCII unreserved characters. The
  code accepts 1–4096 printable ASCII bytes except space, double quote
  and backslash. The helper builds the form and fixes the redirect URI
  to `http://127.0.0.1:PORT/`. The receipt contains only `access_token`.
  Keep this user credential transient, even when the provider also
  returns a refresh token. The helper discards all other fields.
* `td-net infra google impersonate` accepts only that `access_token`
  and an operator-selected `service_account` of the form
  `NAME@PROJECT.iam.gserviceaccount.com`. Both components are lowercase
  labels of 6–30 characters starting with a letter. The helper calls
  [generateAccessToken](https://docs.cloud.google.com/iam/docs/reference/credentials/rest/v1/projects.serviceAccounts/generateAccessToken)
  on `iamcredentials.googleapis.com` for the cloud-platform scope and
  3600 seconds. The receipt contains a distinct service account
  `access_token` and the provider's UTC `expire_time`. The helper
  checks timestamp syntax. Validate its date and remaining lifetime
  before storing or using this credential.

The operator owns account selection and authorization. Keep both
tokens out of agents and build environments. Both use the same
8192-byte bound and syntax as the infrastructure token file.

## Google operator transport

`td-net infra operator METHOD URL` carries one trusted operator request
for project bootstrap, inventory or rehearsal cleanup. Use private pipes
for both streams. Terminal input and output are refused. Write the user's
short-lived bearer token, LF, any request body and EOF to stdin. Do not
write the token to an argument, environment variable, file or log.
The desktop operator controls the project and request contents.
Only grant this transport to a trusted operator. An agent's delegated
commands cannot select it.

Use GET or DELETE without a body. PUT and POST take a compact JSON
object of at most 49152 bytes plus optional LF. Two POSTs require an
empty body under the [IAM](https://docs.cloud.google.com/iam/docs/reference/rest/v1/projects.serviceAccounts/getIamPolicy)
and [Compute](https://docs.cloud.google.com/compute/docs/reference/rest/v1/instances/setDeletionProtection)
contracts. All URLs are literal HTTPS endpoints on Google APIs.

* Resource Manager permits GET of one project and POST for its policy
  read or write. Service Usage accepts service GET by numeric project
  number with `?fields=name,state` and [batch enable](https://docs.cloud.google.com/service-usage/docs/reference/rest/v1/services/batchEnable)
  for Compute, IAM, IAM Credentials, Storage and Resource Manager.
  Operation polling accepts GET on `/v1/operations/ID` with exactly
  `?fields=name,done,error(code)`. ID is one unreserved segment up
  to 256 bytes, excluding dot segments. Operation errors fail closed
  even when the HTTP status is 200.
* IAM permits creating and reading service accounts and custom roles
  in a named project. Account reads and policy calls require a literal
  email address in that project. Role reads use the account-derived
  td forge role IDs. Account policy reads request version 3 with an
  empty POST. Account policy writes use POST.
* Storage permits bucket creation, a named bucket read and bucket
  policy read (version 3) and write (PUT). Staged archives permit the
  same metadata read as the file-backed transport. An archive
  [delete](https://docs.cloud.google.com/storage/docs/json_api/v1/objects/delete)
  requires a positive `ifGenerationMatch` and HTTP 204 for success.
  The receipt is `{"status":204,"body":{}}`.
* Compute permits individual GET and DELETE for the provisioned
  instance, disk, firewall, address, subnet, network and image. Clearing
  deletion protection uses the other empty POST, with the literal query
  `deletionProtection=false`. The operator can read operations and the
  named daily policy. Global snapshot, zonal instant snapshot, disk and object version lists use fixed
  field selections with at most 100 entries and a continuation marker.
  A continuation marker means the inventory is incomplete.

The 90-second deadline, response bounds and JSON envelope above apply.
GETs for IAM service accounts and roles require HTTP 404, error code
404 and status `NOT_FOUND` to report absence. If present, the error
list must contain one `notFound` reason. Compute named reads and
Storage bucket and archive reads use the Compute missing-resource
rule above. A confirmed absence returns `{"status":404,"body":{}}`.
A failed write can have taken effect. Verify state before any retry.

On an operator failure the helper uses a nonzero exit code from
[`OPERATOR_FAILURES`](src/infra/syntax.rs), or 1 for a generic failure.
This communicates common HTTP statuses and a few fixed Google 403
categories to td-infra. A rejected 404 cannot establish absence.
No failure code authorizes using stdout or retrying a request. Keep
provider messages and helper streams private.

## Azure

The [mail server on Azure](../td-infra/MAIL.md) has a transport of its own.

```text
td-net infra azure exchange
td-net infra azure operator METHOD URL
td-net infra azure TOKEN_FILE METHOD URL
td-net infra azure TOKEN_FILE UPLOAD DISK_URL REGION IMAGE.vhd
```

Two hosts are fixed: `login.microsoftonline.com` for `exchange` and
`management.azure.com` for everything that carries a token. Each address
is matched literally against one table before it is parsed, API version
included. A redirect is an error.

`exchange` redeems an
[authorization code](https://learn.microsoft.com/en-us/entra/identity-platform/v2-oauth2-auth-code-flow)
under the rules of the Google sign-in above. Its input is `tenant`,
`client_id`, `code`, `code_verifier` and `port`; there is no client secret.
The helper builds the form, with the redirect address
`http://localhost:PORT` and the management endpoint's default scope. The
receipt holds `access_token` and the number `expires_in`. A refresh token
is discarded.

`operator` reads the administrator's token from standard input, as the
Google operator transport does. It may

* list the subscription's resource groups and read the registration of
  `Microsoft.Compute` and `Microsoft.Network`;
* read and create a resource group, its `NAME-data` disk, that disk's lock
  `keep` and a role assignment on the group.

The `TOKEN_FILE` form is the daily account's. The file is absolute and has
the protections above. It may

* read the `NAME-data` disk and a machine's `IMAGE-os` disk;
* read, create, delete and fill an `IMAGE-upload` disk, and end its grant;
* read and create an image, a security group, a virtual network, a public
  address and a network interface;
* read, create and delete a virtual machine. Its creation carries
  `If-None-Match: *`, so that it cannot change an existing machine.

Both forms refuse a resource group whose name does not start with
`td-infra-`. Neither can delete a group, a data disk, an image or an
address, export a disk, or start, stop or enter a machine.

A write takes one compact JSON object of at most 4096 bytes. Its reply is
the status alone, `{"status":201,"body":{}}`: read the resource to learn
its state, since Azure finishes most writes later. A read answers under the
bounds above. Only a 404 whose error code names a missing resource, group,
lock or role assignment yields `{"status":404,"body":{}}`. Failures use the
operator exit codes.

`UPLOAD` fills one temporary disk in `REGION` from a private fixed VHD. The
helper asks that disk for a write grant. If Azure answers 202, the helper
polls the `Location` it names, which must be a disk operation of the same
subscription and region:
`/subscriptions/ID/providers/Microsoft.Compute/locations/REGION/DiskOperations/ID`
with `monitor=true`, the grant's own `api-version` and no other fields than
`p` and the signature `t`, `c`, `s` and `h`. It is the only address that the
helper follows from a reply to a management request; operations of other
writes are not followed. The helper then writes the pages and ends the
grant, also after a failure. The storage address comes from that grant and
from nowhere else: the caller cannot name one. It must be HTTPS to a managed
disk's host, `md-NAME` with at most one label more, under
`blob.core.windows.net` or `blob.storage.azure.net`, and one signed blob.
Only [page writes](https://learn.microsoft.com/en-us/rest/api/storageservices/put-page)
go there, and the bearer token never does. The signed address is a secret:
it appears in no argument, output, error or file. Ranges of 4 MiB that hold
only zeros are not sent, except the last. A lost page write is repeated at
most twice. The whole takes at most 40 minutes. The receipt counts `bytes`
and those `written`.
