# Forge backups

Use a private **VAULT** on independent storage. Choose a trusted
vault account with a dedicated SSH key for a remote source, or a
trusted local account with database administration and object access
for a local source. The operator SSH command set has no export command.
The backup tool runs once. No service starts automatically.

Supply absolute paths without dot components, repeated separators or
trailing slashes. Keep all paths stable, including ancestors. Use a
private 0700 vault with ancestors owned by root or this account and
writable by neither group nor others. Its filesystem must support
directory locks, directory sync and no-replace rename. Reserve the
vault for one uninterrupted store history. Keep it outside the source
tree, run directory and build environments.

* DB names the trusted td-db-server executable built with the forge.
* RUN names the live server's run directory, such as `/run/td-forge`.
* OBJECTS names the repository's private `objects-STORE` directory.
  On the appliance look under `/var/home/td-git/repo`. STORE is the
  32-digit lowercase hexadecimal store ID. Keep objects immutable and
  suspend object reclamation for the duration.
* VAULT must exist. Give other operators and jobs no write access.
  Every invocation takes the same exclusive nonblocking directory lock.

```text
td-infra backup --apply DB RUN OBJECTS VAULT
td-infra backup --apply DB RUN OBJECTS VAULT --every 86400 --prune
td-infra backup verify DB COPY
```

The first command takes a backup now and retains all copies. For an
opt-in schedule, have an existing timer run the second command every
hour. Each invocation runs once. It reads the start time in the newest
copy's name, in Unix milliseconds, and only takes a new backup after at
least 86,400 seconds since then. A run that is not due reads no copy. One
that is due rechecks the newest copy first. The interval and retention
options work independently. When both appear, give the interval first.
Changing retention takes effect on the next publication. A failed
verification needs investigation.

A newest copy dated later than this machine's clock stops every run and
nothing is deleted, since either date may be the wrong one. If the clock
is behind, set it. If that copy was taken while the clock was ahead, move
it into another private archive.

Read stdout only on exit zero. It contains one JSON receipt with
`type` equal to `backup`, a `status`, the `copy` basename and the
number `pruned`. A new backup reports `published`. A recent backup
reports `current` without reading or writing one: its age says that no
backup is due, not that it is sound. The final command independently
rechecks a copy and reports `verified`. COPY is the absolute path of
the directory named by a receipt. Keep that name intact on transfer.

## Pull from a forge over SSH

Keep the vault on another machine, out of the reach of the forge,
agents and builders. Provision a new Ed25519 key there. On the appliance
delegate its public half to the `backup` role
([delegated keys](../td-forge/OPERATOR.md#build-a-td-forge-disk)):

```sh
ssh operator add-key backup BASE64 vault
```

On another Linux host use a trusted account with access to the database
and objects. Force the literal command
`/absolute/td-forge serve-backup DB RUN REPO` on that key, substituting
stable absolute paths without spaces or shell metacharacters. Use a
private repository directory. Require a trusted SSH server that sets
SSH_ORIGINAL_COMMAND and refuses forwarding, user-controlled startup
and environment overrides.

This key can read every submission, task and report. Keep it separate
from operator and other roles. Removing a key blocks new connections.
End existing sessions too before considering access revoked. No vault
credentials or connection to the vault are needed on the forge.

On the vault host pin the server key independently. Configure a trusted
SSH alias `forge-export` with that destination, user `td-git` on the
appliance, the dedicated identity file and `IdentitiesOnly yes`. Use
an operator-controlled PATH and SSH configuration. Obtain the store
ID once over this verified connection and record the 32 lowercase hex
digits as a fixed argument in the timer's command. Recheck enrollment
after a server change. Never refresh the pin automatically.

```text
ssh -T forge-export backup-store
td-infra backup --apply DB ssh:forge-export STORE VAULT --every 86400 --prune
```

Schedule the second command hourly on the vault machine. It applies
the local interval and retention policy. A recent copy skips
the connection. A due run uses one noninteractive SSH connection
and may take as long as its data needs. An hour in which neither side
moves a byte ends it. Use matching forge and vault releases with
[backup protocol 2](../td-forge/DESIGN.md#remote-logical-export).
The vault must be able to send requests on SSH stdin. Leave
`StdinNull` off. An incompatible endpoint fails the backup.

The first pull transfers the full export. Later pulls still transfer
all metadata and object names. The vault tells the pinned server which
of those names are present in its latest verified copy and requests
only missing bodies. A damaged latest copy stops the job. Each
published copy has its own files and restores independently after
retention. Server staging and verification still read all objects.
Budget for the metadata and all objects, including reuse, in a complete
additional copy on each host. The vault gives a pull what `df` says its
file system has free as the pull starts, less a sixteenth for its other
users, and counts at least 4 KiB a file. A pull that needs more stops,
says so, removes its stage and leaves the earlier copies.

SSH publication receipts report `object_bytes_received` over SSH
and `object_bytes_reused` from the vault. These count object bodies
only. Include metadata, inventory and transport overhead in the
traffic budget. A [checkpoint](SIZING.md#backup-traffic) adds a
manifest and a segment. A merged segment transfers in full even if
the vault holds all earlier segments. Set storage quotas and supervise
the job including its children. Alert on nonzero exit and on stale
or absent receipts. A source controlled by an attacker could supply
consistent but unwanted state. Retain a separately protected archive
outside automatic pruning.

The sender serializes exports on the private `REPO/.backup` directory.
Its lock is held by the sender and by every td-db-server it starts, so
the next export that gets the lock removes what an interrupted one left.
It takes only directories named `export-*` for that and refuses to run
beside anything else.

## Publication and retention

The CLI takes a [logical export](../td-forge/DESIGN.md#backing-up-a-repository)
while td-db serves requests. It compares the export's store ID with
OBJECTS, copies the registered immutable packs and reports and verifies
the pair with td-db-server. It checks the file inventory as well.
It syncs the private stage and publishes it under
`td-forge-STORE-MILLISECONDS-SHA256` with a no-replace rename, syncs
the vault and verifies again. A SHA-256 checks corruption. It cannot
authenticate a backup controlled by a different writer. Treat contents
as sensitive and use separate access controls for off-machine copies.

Only `--prune` authorizes deletion. It keeps 7 daily and 8 weekly copies
unless `--daily COUNT` and `--weekly COUNT`, in that order after it, say
otherwise: at least 2 daily, 0 or more weekly, 4095 in all. The daily
copies are the newest of each of the latest days that have one, the
weekly copies the newest of each of the latest weeks, from Monday, that
have none among the daily ones. Days and weeks are UTC, taken from the
copies' names. The newest two copies always count as daily ones.

The two counts together say how many copies the vault holds. While it
holds no more, nothing is deleted. Above that the oldest copies that are
neither daily nor weekly go first, so a scheduled run that adds one copy
deletes one. No date is compared with the clock: a clock that was wrong
can move a copy to another day or week, but cannot make a run delete more
copies. A clock that keeps running ahead makes backups due too early and
so shortens the time the copies reach back.

Pruning starts
after the new copy and the previous copy have both passed verification.
It rechecks each older managed pair before retiring it. Reserve names
beginning with `td-forge-` for the CLI. A vault can hold at most 4096
managed copies. Move older verified copies into another private archive
before reaching that limit if retaining all copies.

After an error inspect the vault before retry. A published copy can
exist even after a failed sync, receipt or retention pass. Check the
copy with `backup verify`. A run cut short by a power cut or a kill can
leave `.td-infra-export`, a copy never published, or `.td-infra-retired`,
one whose deletion had begun. The next due run removes both, once the
newest copy has passed verification. The vault's lock is held by the run
and by every td-db-server it starts, so it never removes what is still
being written. Keep a separately protected known-good archive.
A restore can reuse a store ID. Start a fresh vault after restore.

## Restore on an isolated machine

Keep the original vault intact. With the receiver isolated, transfer
one complete verified COPY under its exact receipt name into a private
vault on the replacement using trusted storage. Check the name against
the separately retained receipt. Recheck file ownership and modes.
Run as the intended database owner with matching binaries and schema.
Choose a new absolute destination outside the vault, below a trusted
private directory, and size the store in MiB to fit the export.

```text
td-infra backup verify DB COPY
td-infra backup restore --apply DB COPY NEW 256M
```

Restore verifies the export and its inventory, copies and rechecks the
objects, imports into a fresh database, then publishes NEW containing
`db` and `repo` together without replacing an existing path. It reports
the copy, source commit, set barrier and elapsed milliseconds. It never
starts services or clears the barrier. After interruption inspect NEW
and any sibling `.td-infra-restore` before retrying.

Follow the forge's [restore procedure](../td-forge/DESIGN.md#backing-up-a-repository)
with the new store and a fresh run directory. Fence old writers before
cutover. Keep the replacement offline while lifting the barrier and
checking refs and objects. Reauthorize agents, restore trusted settings
and reconcile mirrors separately. Logical backups omit host keys,
certificates, machine configuration and unpublished state outside the
database and its immutable inventory. Maintain whole-disk backups too.

## Rehearsal

To exercise the CLI with a disposable repository, Git and private
database sockets from a trusted checkout, run the following after
building td-builder. Supply the schema from the same checkout as the
forge binary. The test takes these inputs as a set.

```sh
cargo build --release --frozen --manifest-path td-db-server/Cargo.toml
cargo build --release --frozen --manifest-path td-forge/Cargo.toml
TD_TEST_DB="$PWD/td-db-server/target/release/td-db-server" \
TD_TEST_FORGE="$PWD/td-forge/target/release/td-forge" \
TD_TEST_SCHEMA="$PWD/td-forge/forge.tdb" \
TD_TEST_TRUSTED_ROOT=private \
cargo test --frozen --manifest-path td-infra/Cargo.toml --test backup -- --ignored
```

To include the off-host transport, add `TD_TEST_BACKUP_SSH_BIN=/bin`
on a td test machine with td-ssh, td-ssh-keygen and td-sshd. This uses
fresh keys and a loopback server under one account.

To boot a disposable replacement too, prepare the trusted
[td guest kit](../td-forge/OPERATOR.md#run-checks-in-disposable-td-guests)
and run from the checkout root with KVM access.

```sh
TD_TEST_DB="$PWD/td-db-server/target/release/td-db-server" \
TD_TEST_FORGE="$PWD/td-forge/target/release/td-forge" \
TD_TEST_SCHEMA="$PWD/td-forge/forge.tdb" TD_TEST_BACKUP_SSH_BIN=/bin \
TD_TEST_BACKUP_KVM="$kit" TD_TEST_TRUSTED_ROOT=private-kvm TD_RUN_CAPPED_MIB=3072 \
cargo test --release --frozen --manifest-path td-infra/Cargo.toml \
    --test backup -- --ignored online_export_and_restore --nocapture
```

The test stops the source, boots a fresh offline td guest with a copy
of the remote backup, restores as an unprivileged account, checks that
the barrier blocks the forge, then clears it in isolation and compares
refs and runs `td-forge fsck`. The guest timing includes boot through
shutdown and excludes staging. This exercises a small disposable
repository and the data recovery procedure. Rehearse the complete
appliance and its separately managed settings before a real cutover.
