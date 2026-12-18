# Sizing a td forge

**Separate disk use from network traffic.** A fresh td backup used
about 101 MB over SSH. Just one [pack checkpoint](../td-forge/DESIGN.md#pack-storage)
doubled the full copy size. Each new checkpoint still needs space in
every subsequent copy. [Incremental SSH pulls](BACKUP.md#pull-from-a-forge-over-ssh)
transfer each new pack once while the latest verified copy stays in
the vault. Include export metadata, inventory and SSH framing on
every pull. Budget for a full transfer when starting a fresh vault.

## Full history on a disposable forge

The input was the complete SHA-1 history of main at
`76cd8d67a90dc7a5cdf90649789b4b19908cb788`, with 6,079 commits,
98,987 Git objects and 77,208 deltas. Only main was imported.
The first private submission added 27 lines across three Rust files.
The prepared candidate bundle required the main tip and used 1,501
bytes. This excludes synchronizing main, checks and reports.

| Operation | td-forge outbound bytes | Git 2.56.0 outbound bytes |
|---|---:|---:|
| Full bare clone of main | 100,981,087 | 100,982,003 |
| First private push, reply | 2,303 | 2,471 |
| Fetch topic from main after first push | 3,771 | 4,087 |
| Fetch topic from push 1 to 64 | 13,239 | 7,219 |
| Fetch topic from push 64 to 65 | 100,990,099 | 5,279 |

The first push sent 3,919 bytes to the forge and 3,967 to Git.
Pushes 2 through 65 each carried one empty commit on the same topic.
At 65 the forge wrote a new complete pack. The client had the previous
tip but it preceded the new root. Negotiation fell back to a full
transfer. Budget for this on clients fetching across
checkpoints. Counts include each fresh SSH session, excluding TCP/IP
headers and retransmissions. Public HTTPS and cloud routing can differ.

| After push | Private repo bytes | Full vault copy bytes | Backup outbound bytes |
|---|---:|---:|---:|
| 0 | 103,720,907 | 100,913,200 | 101,347,603 |
| 1 | 106,593,285 | 100,915,205 | 101,150,919 |
| 64 | 106,606,467 | 100,945,757 | 101,311,191 |
| 65 | 210,340,330 | 201,806,983 | 202,099,919 |

The backup outbound column measures full transfers to a fresh vault.
The repo and vault columns sum logical file lengths. Add the separate
td-db file (64 MiB here), public snapshots, staging, filesystem overhead
and the rest of the installation. The first push stored a 1,353-byte pack and a
2,871,025-byte replaceable topic index. A vault copy includes the
metadata export and all registered objects, including earlier packs.
Derived indexes stay on the forge. Leave room for one additional
full copy at each end. After stopping the original services, the
last copy restored into a fresh local database. The barrier blocked
access until cleared in isolation. Both tips matched and passed
`td-forge fsck`.

### Measurement method

Use release binaries with separate forced commands behind a loopback
td-sshd server. Count bytes in each direction with a transparent TCP relay
between the SSH client and server, from connect through EOF. Do not
reuse connections. Compare each clone's pack digest with the source
pack and check the tip after each fetch. Run one operation at a time.
Clone counts are medians of five pairs alternating which server goes
first. The backup after push 1 is the median of three pulls. Other
transfers are single observations. SSH framing varies between runs.

In this run, median Git client times from `GIT_TRACE_PERFORMANCE` were
4.87 s for a bare forge clone and 5.96 s for stock Git. Pushes 2–64
took a median 280 ms and 258 ms respectively, with the forge first
each time. Push 65 took 3.44 s and 277 ms. These include SSH setup on
a shared development host. Cloud latency will differ.

## Project a month of full transfers

Count advances per pack series. The first-parent history contains
2,148 commits over the 31 UTC days from November 17 through December
17, 2026. A landing can carry multiple commits. Model the possible range
by varying the number of commits in each landing.

```sh
git log --first-parent --format=%ct 76cd8d67a
```

Start with a fresh import. For each day count the cumulative timestamps
since the start of that window through the end of the day. Assume one
main advance per commit. Divide the count by 65 and round down for the
number of new full checkpoints so far. For one daily export, charge
101,000,000 bytes for the initial pack and again for each checkpoint
so far. Divide the month's sum by 2³⁰ for GiB.

* Daily exports to fresh vaults repeat the latest and older checkpoints 278 times
  in total. Including 31 copies of the initial pack gives **29.1 GiB**.
  The series ends with 33 checkpoints. Even with no further changes,
  the next 31 daily exports use
  **99.1 GiB**. With one advance per two commits the corresponding
  figures are 15.2 GiB and 49.6 GiB.
* With one continuing vault, the initial pack and 33 checkpoints
  transfer once each, about **3.2 GiB** in the first month. They
  contribute zero further body bytes while unchanged. Include
  increments and reports separately. The full-transfer figures still
  approximate cumulative logical writes on the vault.
* Twenty full clones a day add **58.3 GiB** per 31 days. Allow for
  full fetches after checkpoints, other branches, growing packs,
  reports, ordinary traffic and snapshot churn separately.

Compare the sum with the [production allowance](PRODUCTION.md#check-the-monthly-target-offline).
Monitor actual transfers and storage before relying on the schedule.
If exports approach the allowance, revisit backup frequency and the
recovery window together. Retain verified backups. The forge has
no automatic collection of old packs.

## Repeat on a new revision

Use a trusted checkout, disposable SSH identities on loopback and
a private scratch directory `out` with a short absolute path.
Use no production aliases, keys or mirrors. Build the
[release executables](BACKUP.md#rehearsal) including
`cargo build --release --frozen --manifest-path td-infra/Cargo.toml`.
Set `forge`, `db` and
`infra` to their absolute paths and start a [private td-db
server](../td-forge/DESIGN.md#local-branch-transactions) with a fresh
64 MiB database. Record the source commit and installed Git version.

```sh
git init --bare "$out/stock.git"
git -C "$out/stock.git" -c gc.auto=0 fetch --no-tags "$PWD" HEAD:refs/heads/main
git -C "$out/stock.git" symbolic-ref HEAD refs/heads/main
git -C "$out/stock.git" -c pack.threads=1 bundle create "$out/base.bundle" refs/heads/main
"$forge" verify-bundle "$out/base.bundle"
"$forge" init "$out/repo" sha1
"$forge" update-refs "$out/repo" refs/heads/main - "$out/base.bundle"
```

Protect main with a test split suite. Give the [trusted SHA-1
agent](../td-forge/OPERATOR.md#give-an-agent-a-topic) alias `submit`
the topic `refs/heads/work/topic` in `td.git`. Give the
[vault](BACKUP.md#pull-from-a-forge-over-ssh)
a separate export key and pin the store ID. On two further keys force
`git upload-pack` and `git receive-pack` with the absolute path of
`stock.git`. SSH aliases here name only these disposable origins.
Use the distinct stock aliases instead of `submit` for the corresponding
read and write commands, omitting the `/topic` suffix on stock fetches.
Set `vault` to an empty private directory and `store` to the pinned
store ID. Run the backup command below once before the first push.
Use a fresh vault for each full transfer, or keep one vault and
record the received and reused object bytes for incremental pulls.

```sh
GIT_TRACE_PERFORMANCE=1 git -c protocol.version=0 clone -q --bare \
    --single-branch --branch main submit:td.git "$out/client.git"
git -C "$out/client.git" fsck --strict --full
git clone --shared "$out/client.git" "$out/work"
git -C "$out/work" switch -c work/topic
```

Use a fresh destination for each clone. Apply the
[build fixture](../td-forge/tests/support/integrate/qualify-build.txt)
in `work`. Split at each line containing only `---`. Within each
section append the text after the first line to the file named on
that line, preserving the blank line and final newline. Commit once
and push the same HEAD to both disposable receivers.

```sh
git -C "$out/work" -c protocol.version=0 push submit:td.git HEAD:refs/heads/work/topic
git -C "$out/client.git" -c protocol.version=0 fetch -q submit:td.git/topic refs/heads/work/topic
git -C "$out/client.git" update-ref refs/heads/work/topic FETCH_HEAD
"$forge" submission-log "$out/repo" refs/heads/work/topic
"$infra" backup --apply "$db" ssh:vault "$store" "$vault"
# Set copy to the name from the publication receipt.
"$infra" backup verify "$db" "$vault/$copy"
```

Sum regular file lengths in the copy and in `repo` separately. After
backing up the first private submission,
[prepare the candidate](../td-forge/OPERATOR.md#pick-one-item), save
its bundle and verify it with `git bundle verify` against the clone.
For the checkpoint test, push one empty commit at a time with
`git commit --allow-empty -m "Advance $i"` in `work` for each `i` from
2 to 65. Fetch and save the topic ref again at 64 and 65 and take
a new backup at each point. Compare the latest export to a [fresh
restore](BACKUP.md#restore-on-an-isolated-machine) before discarding
the test directory.
