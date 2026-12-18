# Check a forge image offline

Run the first check before building and repeat it with the completed raw
disk before packaging. For a profile with `disk_gib` set to 100, use

```sh
td-infra preflight profile.json enrollment login.pub admin.pub
./build-server-image --forge enrollment --authorized-keys login.pub --admin-key admin.pub --size 100 --out dist/forge.raw
td-infra preflight profile.json enrollment login.pub admin.pub dist/forge.raw
```

Keep the inputs under your control throughout this sequence. Preflight
reads only local files and emits one JSON line on success. It needs no
private keys, credentials, network, mounted disk or root privileges.
It neither accepts CA terms for you nor submits a certificate order.

## Inputs

Use the [forge enrollment format](../td-forge/OPERATOR.md). Each public
input must be a regular UTF-8 file of at most 64 KiB. Use real files and
a real enrollment directory in place of symlinks.

- In each of `login.pub`, `admin.pub` and `enrollment/operator.pub`
  supply one to 64 plain Ed25519 public keys, one per line. Blank
  lines and comments are ignored. Duplicate blobs within a file count
  once even with different comments. The same key may appear in any
  combination of files. Review `login_keys`, `admin_keys` and
  `operator_keys` against your intended grants. A shared key gives
  its holder every role that names it.
- Set `listen` to `direct`. Both `public` and `review` must match the
  respective hostnames in the profile and include the contact, HTTPS
  directory URL and `--defer-acme`. An immediate terms flag fails
  preflight. The `"acme":"deferred"` receipt covers those inputs.
  Confirm the running machine with `ssh operator https-status`.
  The image build still runs
  the deployment's `td-https --check` for the full ACME syntax.
- Supply `primary`, `backup` and `known_hosts` with a matching Ed25519
  pin for each SSH destination. Verify pins independently. For a local
  rehearsal both local receivers must use the same object format.
  A nonzero `local_receivers` in the output means at least one copy
  will share the forge disk.

## What disk_checked covers

With a raw disk, preflight checks its exact size, both GPT copies, the
td partition types, labels and extents, FAT32 boot sector markers, and
the Btrfs primary superblock checksum, geometry and volume size. Omit
the disk to check the public inputs alone (`"disk_checked":false`).

The checks cannot establish which enrollment was installed in the disk,
whether it will boot, or who controls a key, hostname or destination.
Keep the disk private and unbooted before import. Verify guest identity,
access, both HTTPS origins and mirror delivery before serving traffic.
