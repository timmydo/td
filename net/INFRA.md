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
  be read at each scope. For opt-in snapshots the helper also permits
  named reads and collection inserts for regional resource policies
  and POST to a named zonal disk's addResourcePolicies method.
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
