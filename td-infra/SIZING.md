# Sizing a td forge

A fresh td backup used about 101 MB over SSH. After two
[pack checkpoints](../td-forge/DESIGN.md#pack-storage) the complete
vault copy still fit in 101 MB. Keep a persistent vault to
[transfer each new object once](BACKUP.md#pull-from-a-forge-over-ssh).
Each copy on disk includes every registered object.

## Full history on a disposable forge

The input was the complete SHA-1 history of main at
`76cd8d67a90dc7a5cdf90649789b4b19908cb788`. This input has 6,079 commits
and 98,987 Git objects. Only main was imported. The first private
submission added 27 lines across three Rust files. Its candidate
bundle used 1,489 bytes and required the main tip. Pushes 2 through
130 each carried one empty commit on that topic. This small workload
isolates checkpoint overhead. It excludes builds, reports and landings.

The control at `3b2de530c` wrote a complete pack every 65 advances.
The segmented measurements used `45ba4507b`. The timings exclude a
subsequent check of the advertised root and series at publication.
Both versions used incremental SSH backups and the same submitted
commits. The shared seed and all 128 ordinary increment files
matched by digest. The initial pack had 100,830,923 bytes and SHA-256
`510f714585ae2b785dd9fafb58c0c930b765fa0fe906a4d76cfcaf50e06a743d`.

### Git traffic

| Outbound bytes | Control | Segmented | Git 2.56.0 |
|---|---:|---:|---:|
| Full bare clone | 101,238,967 | 101,260,523 | 100,965,175 |
| First push reply | 2,303 | 2,303 | 2,435 |
| Fetch topic after push 1 | 3,763 | 3,763 | 4,071 |
| Fetch from push 1 to 64 | 13,147 | 13,147 | 8,435 |
| Fetch from push 64 to 65 | 13,299 | 13,299 | 5,431 |
| Fetch from push 65 to 129 | 22,883 | 22,883 | 11,515 |
| Fetch from push 129 to 130 | 4,407 | 4,451 | 5,999 |

The first push sent 3,911 bytes to the forge and 3,959 to Git.
The final fetch sent 71,531 bytes from the client to the segmented
forge and 4,251 to Git. Count negotiation traffic in both directions
when sizing client links. At each checkpoint the client held the
preceding tip. The [checkpoint cache](../td-forge/DESIGN.md#verified-snapshot-indexes)
allowed a thin response after verifying just the newest segment
at those two points. Budget for a full fetch when no offered tip
matches a verified boundary. A logical restore omits that cache.

### Backup traffic

The outbound columns include metadata, object names and SSH.
The last two columns split object bodies from the segmented forge's
backup receipt. Counts are bytes. Each run kept one vault throughout.
Repeat rows forced another backup immediately on unchanged input.

| Pull | Control outbound | Segmented outbound | Received bodies | Reused bodies |
|---|---:|---:|---:|---:|
| Import | 101,357,851 | 101,127,167 | 100,830,923 | 0 |
| Push 1 | 67,699 | 68,363 | 1,341 | 100,830,923 |
| Repeat 1 | 66,267 | 66,931 | 0 | 100,832,264 |
| Push 64 | 104,767 | 105,487 | 11,404 | 100,832,264 |
| Push 65 | 101,379,479 | 101,727 | 10,949 | 100,843,668 |
| Push 129 | 129,243 | 128,823 | 11,631 | 100,854,617 |
| Push 130 | 101,367,547 | 134,955 | 20,682 | 100,866,248 |
| Repeat 130 | 113,611 | 114,071 | 0 | 100,886,930 |

At 65 the forge wrote a 10,877-byte segment. At 130 it merged both
groups of advances into a 20,610-byte segment. Each checkpoint
added a 72-byte manifest referencing the original pack and the new
segment. Earlier increments, segments and manifests remain registered
for historical reads. Large changes can still produce large segments.
The server stages and verifies every object. Keep room for an
additional full copy at each end.

### Storage and recovery

| After push | All pack bytes | Manifest bytes | Index bytes | Full vault copy bytes |
|---|---:|---:|---:|---:|
| 0 | 100,830,923 | 0 | 2,870,735 | 100,894,688 |
| 1 | 100,832,264 | 0 | 5,741,760 | 100,896,681 |
| 64 | 100,843,668 | 0 | 5,743,587 | 100,927,282 |
| 65 | 100,854,545 | 72 | 5,745,468 | 100,938,518 |
| 129 | 100,866,176 | 72 | 5,747,324 | 100,969,093 |
| 130 | 100,886,786 | 144 | 5,749,205 | 100,990,062 |

Sum the first three byte columns for logical repository size.
At 130 it was 106,636,135 bytes against 314,045,391 on the control.
The original index and a replaceable topic index account for all
but two 1,852-byte boundary tables. Derived indexes stay on the
forge. The control vault copy at 130 used 302,650,877 bytes.
Add the separate td-db file (64 MiB here), public snapshots, staging,
filesystem overhead and the rest of the installation.

After stopping the original services we restored the latest
copy into a fresh local database. The barrier blocked access until
cleared in isolation. Both refs matched and passed `td-forge fsck`.

### Measurement method

Use release binaries with separate forced commands behind a loopback
td-sshd server. A TCP relay counted bytes in each direction from
connect through EOF. Counts include SSH framing and exclude TCP/IP
headers and retransmissions. Each operation used one connection.
The byte tables use a single complete run per version. The stock Git
column comes from the run paired with the segmented forge.

| Median client time | Control | Segmented | Git 2.56.0 |
|---|---:|---:|---:|
| Bare clone | 2.03 s | 3.07 s | 4.46 s |
| Ordinary push | 37 ms | 35 ms | 25 ms |
| Checkpoint push | 1,896 ms | 66 ms | 27 ms |
| Fetch across checkpoint | 88 ms | 26 ms | 23 ms |

Use `GIT_TRACE_PERFORMANCE` on the Git client. Include two further
replays from fresh stores per version, omitting backup, restore and
full scrubs in those replays. Each column covers three clones, 381
ordinary pushes (2–64 and 66–129) and six checkpoint pushes and
fetches (65 and 130). Git timings are paired with the segmented
forge. These measurements include SSH setup on a shared host.
Checkpoint pushes ranged from 288 to 5,565 ms on the control and
56 to 87 ms on the segmented forge. Even ordinary pushes occasionally
took seconds. Public HTTPS and cloud routing may differ.

## Project a month

The 31 UTC days from November 17 through December 17, 2026 contain
2,148 first-parent commits through `76cd8d67a`. Model the same volume
of work appended to one import of the measured pack on one branch.
A landing can include multiple commits. Group consecutive commits in
first-parent order and charge each group on its final commit's day.

For a size estimate use Git 2.56.0 on that history. Let `old` be the
first parent of the group's first commit and `tip` its final commit.

```sh
git log --first-parent --format='%ct %H %P' 76cd8d67a
printf '%s\n^%s\n' "$tip" "$old" | git -c pack.threads=1 pack-objects \
    --thin --stdout --revs --delta-base-offset | wc -c
```

Count each ordinary pack once. At every 65th advance replace that
advance's pack with a new segment and manifest. For checkpoint number
`n` starting at 1, merge the most recent `65 × k` advances where `k`
is the largest power of two dividing `n`. Sum their pack lengths minus
32 bytes each, then add back one 12-byte header and one 20-byte
trailer for the segment. Count 40 bytes plus 32 per set bit of `n`
for the manifest. Each control checkpoint contains all accumulated
entries including the seed.
Keep historical objects in both models. A persistent vault receives
each object once. Fresh daily vaults receive the cumulative inventory
at the end of each day.

| Commits per advance | Checkpoints | Control persistent | Segmented persistent | Segmented daily fresh |
|---|---:|---:|---:|---:|
| 1 | 33 | 3.71 GiB | 0.21 GiB | 3.83 GiB |
| 2 | 16 | 1.86 GiB | 0.20 GiB | 3.70 GiB |

These estimates include **pack and manifest bodies only**. In the
one-commit model, 100.8 MB of seed, 26.8 MB of ordinary increments,
99.0 MB of segments and 3,976 bytes of manifests accumulate in the
first month. Actual pack selection, compression, reuse across branches
and activity will vary.
Account separately for reports, new branches, growing inventories,
metadata, SSH framing and replacement vaults. Even unchanged backups
send the inventory and metadata.

Twenty full clones a day at 101 MB each add 58.3 GiB over 31 days.
At the [example rate](production-budget.example.json) of $0.12/GiB,
those clones and 0.21 GiB of backup bodies cost about $7.02.
Include fetches, mirrors, builder traffic, public reads and protocol
overhead in the [100 GiB allowance](PRODUCTION.md#check-the-monthly-target-offline).
Round the combined estimate up to whole GiB for the budget command.
Track actual transfers and revisit the schedule and recovery window
together if needed. Retain verified backups.

## Repeat on a new revision

Use a trusted checkout, disposable SSH identities on loopback and
a private scratch directory `out` with a short absolute path.
Use no production aliases, keys or mirrors. Build the
[release executables](BACKUP.md#rehearsal) including
`cargo build --release --frozen --manifest-path td-infra/Cargo.toml`.
Set `forge`, `db` and `infra` to their absolute paths and start a
[private td-db server](../td-forge/DESIGN.md#local-branch-transactions) with a fresh
64 MiB database. Record the source commit and installed Git version.

```sh
git init --bare "$out/template.git"
git -C "$out/template.git" -c gc.auto=0 fetch --no-tags "$PWD" HEAD:refs/heads/main
git -C "$out/template.git" symbolic-ref HEAD refs/heads/main
git -C "$out/template.git" -c pack.threads=1 bundle create "$out/base.bundle" refs/heads/main
git clone --bare --no-local "$out/base.bundle" "$out/stock.git"
git -C "$out/stock.git" symbolic-ref HEAD refs/heads/main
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
Use the same vault throughout the sequence. Record the received and
reused object bytes in each publication receipt.

```sh
GIT_TRACE_PERFORMANCE=1 git -c protocol.version=0 clone -q --bare \
    --single-branch --branch main submit:td.git "$out/client.git"
git -C "$out/client.git" fsck --strict --full
git clone --shared "$out/client.git" "$out/work"
git -C "$out/work" switch -c work/topic
```

Also clone main from stock Git into a separate bare client. Use this
client when fetching the topic from stock. Use the same base bundle as
the input to both servers. Apply the
[build fixture](../td-forge/tests/support/integrate/qualify-build.txt)
in `work`. Split at each line containing only `---`. Within each
section append the text after the first line to the file named on
that line, preserving the blank line and final newline. Commit once
and push the same HEAD to both disposable receivers. Use the same
author, committer and timestamps across runs. For these measurements
both identities were `Test <test@example.invalid>` and both dates
were Unix time `1797000000 + i` with offset `+0000` for push number
`i`. Use `Advance 1` as the first commit message. Push to the forge
first on odd advances and to stock Git first on even advances.

```sh
git -C "$out/work" -c protocol.version=0 push -q submit:td.git HEAD:refs/heads/work/topic
git -C "$out/client.git" -c protocol.version=0 fetch -q submit:td.git/topic refs/heads/work/topic
git -C "$out/client.git" update-ref refs/heads/work/topic FETCH_HEAD
"$forge" submission-log "$out/repo" refs/heads/work/topic
"$infra" backup --apply "$db" ssh:vault "$store" "$vault"
# Set copy to the name from the publication receipt.
"$infra" backup verify "$db" "$vault/$copy"
```

Sum regular file lengths in the copy and in `repo` separately. After
backing up the first private submission, repeat the pull once. Then
[prepare the candidate](../td-forge/OPERATOR.md#pick-one-item), save
its bundle and verify it with `git bundle verify` against the clone.
For the checkpoint test, push one empty commit at a time with
`git commit --allow-empty -m "Advance $i"` in `work` for each `i` from
2 to 130. Fetch and save the topic ref again at 64, 65, 129 and
130 on both clients. Take a new backup at each point. At 130 repeat
the pull once, then run `git fsck --strict --full` in both bare clones.
Stop all test services. Perform a [fresh restore](BACKUP.md#restore-on-an-isolated-machine)
from that last vault copy and check both branches before discarding
the test directory.
