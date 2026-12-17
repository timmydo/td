# Local forge backups

Use a private **VAULT** on independent storage and a trusted local account
with database administration and object access. On the appliance, td-git
owns the serving store. The operator SSH command set does not expose an
export. This host tool installs no daemon or new privilege. A local
supervisor can run it as that account when installed there.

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
td-infra backup --apply DB RUN OBJECTS VAULT --every 86400 --keep 7
td-infra backup verify DB COPY
```

The first command takes a backup now and retains all copies. For an
opt-in schedule, have an existing timer run the second command every
hour. Each invocation runs once. It rechecks the newest copy and
only takes a new backup after at least 86,400 seconds since its start
time, recorded as Unix milliseconds. The interval and retention
options work independently. When both appear, give the interval first.
Changing retention takes effect on the next publication. A failed
verification or clock rollback needs investigation.

Read stdout only on exit zero. It contains one JSON receipt with
`type` equal to `backup`, a `status`, the `copy` basename and the
number `pruned`. A new backup reports `published`. A recent backup
reports `current` without writing. The final command independently
rechecks a copy and reports `verified`. COPY is the absolute path of
the directory named by a receipt. Keep that name intact on transfer.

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

Only `--keep COUNT` authorizes deletion. Use 2 to 4095. Pruning starts
after the new copy and the previous copy have both passed verification.
It rechecks each older managed pair before retiring it. Reserve names
beginning with `td-forge-` for the CLI. A vault can hold at most 4096
managed copies. Move older verified copies into another private archive
before reaching that limit if retaining all copies.

After an error inspect the vault before retry. A published copy can
exist even after a failed sync, receipt or retention pass. Check the
copy with `backup verify`. Inspect any `.td-infra-export` or
`.td-infra-retired` left by an interruption when all writers are stopped
before moving it aside. Keep a separately protected known-good archive.
A restore can reuse a store ID. Start a fresh vault after restore.

## Rehearsal

Follow the forge's [restore procedure](../td-forge/DESIGN.md#backing-up-a-repository)
on a fresh isolated store. Keep the original copy intact and fence
writers before cutover. Logical backups omit host keys, certificates,
machine configuration and unpublished state outside the database and
its immutable inventory. Maintain whole-disk backups too.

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
