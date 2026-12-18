# Sizing a td forge

**Separate disk use from network traffic.** A fresh td backup used
about 101 MB over SSH. One [pack checkpoint](../td-forge/DESIGN.md#pack-storage)
doubled the size of the independent copy on disk. Keep a persistent
vault to [transfer each new pack once](BACKUP.md#pull-from-a-forge-over-ssh).
A new vault needs every registered object, including earlier packs.

## Full history on a disposable forge

The input was the complete SHA-1 history of main at
`76cd8d67a90dc7a5cdf90649789b4b19908cb788`. This input has 6,079 commits
and 98,987 Git objects. Only main was imported. The first private
submission added 27 lines across three Rust files. The prepared
candidate bundle used 1,501 bytes and required the main tip. This
excludes synchronizing main, checks and reports. Pushes 2 through 65
each carried one empty commit on the same topic.

Both runs used the **same pack and submitted commits**. The control
ran the forge at `f013b704b`. Its backup protocol 1 always sent every
registered object body, even to a populated vault. This is the body
volume of a fresh vault under protocol 2. The protocol framing and
SSH traffic can differ. All 66 object files matched by digest between
runs. The initial pack had 101,029,505 bytes, 77,206 deltas and SHA-256
`7fe61fc3d1e8c59805a60ab07a7b6549ff19be4908dbec439528eaf68a257e54`.

### Git traffic

| Outbound bytes | Control | td-forge | Git 2.56.0 |
|---|---:|---:|---:|
| Full bare clone | 101,419,943 | 101,444,223 | 101,164,207 |
| First push reply | 2,303 | 2,339 | 2,435 |
| Fetch topic after push 1 | 3,771 | 3,771 | 4,087 |
| Fetch from push 1 to 64 | 13,115 | 13,115 | 7,147 |
| Fetch from push 64 to 65 | 101,468,043 | 13,259 | 6,035 |

The first push sent 3,919 bytes to the forge and 3,967 to Git.
At 65 the forge wrote a new complete pack. The private client had
the preceding tip. The [checkpoint cache](../td-forge/DESIGN.md#verified-snapshot-indexes)
let the forge send a suffix from a matching tip. The forge still reads
and verifies the entire checkpoint. Budget for a full fetch if no
offered tip matches a verified boundary. A logical restore omits
the cache, leaving only the current series for negotiation.

### Backup traffic

All figures below are bytes. Outbound counts include metadata,
object names and SSH. The last two columns split the object bodies
in the protocol 2 receipt. Keep one vault throughout except for the
final independent pull into an empty vault. Repeats force another
backup immediately on unchanged input.

| Pull | Protocol 1 outbound | Protocol 2 outbound | Received bodies | Reused bodies |
|---|---:|---:|---:|---:|
| Import | 101,534,079 | 101,535,371 | 101,029,505 | 0 |
| Push 1 | 101,512,191 | 67,715 | 1,353 | 101,029,505 |
| Repeat 1 | 101,532,827 | 66,347 | 0 | 101,030,858 |
| Push 64 | 101,595,067 | 105,779 | 11,355 | 101,030,858 |
| Push 65 | 203,118,399 | 101,579,103 | 101,040,315 | 101,042,213 |
| Repeat 65 | 203,042,051 | 90,015 | 0 | 202,082,528 |
| Empty vault at 65 | 203,060,263 | 202,882,539 | 202,082,528 | 0 |

A mixed pull at push 65 retrieved one new checkpoint and reused
the initial pack and all 64 increments. Subsequent pulls still
transfer the growing inventory. The server stages and verifies
every object. The vault publishes complete, independently restorable
copies. Keep room for an additional full copy at each end.

| After push | Private repo bytes | Full vault copy bytes |
|---|---:|---:|
| 0 | 103,900,240 | 101,092,533 |
| 1 | 106,772,618 | 101,094,538 |
| 64 | 106,785,800 | 101,125,090 |
| 65 | 210,700,848 | 202,165,649 |

These are logical file lengths. Add the separate td-db file (64 MiB
here), public snapshots, staging, filesystem overhead and the rest
of the installation. The first push stored a 1,353-byte pack and a
2,871,025-byte replaceable topic index. Derived indexes stay on the
forge. After stopping the original services we restored the latest
copy from the persistent vault into a fresh local database. The
barrier blocked access until cleared in isolation. Both tips matched
and passed `td-forge fsck`.

### Measurement method

Use release binaries with separate forced commands behind a loopback
td-sshd server. Count bytes in each direction with a transparent TCP
relay between the SSH client and server, from connect through EOF.
Use one connection per operation. Counts include SSH framing and
exclude TCP/IP headers and retransmissions. Compare clone pack digests
with the source pack and check the tip after each fetch. Clone counts
are medians of five pairs alternating which server goes first. Other
transfer rows are single observations. Git 2.56.0 is the stock server
paired with the current forge. Public HTTPS and cloud routing may differ.

Median client times from `GIT_TRACE_PERFORMANCE` were 2.10 s for
a bare forge clone and 2.55 s for stock Git. Pushes 2–64 took a
median 209 ms and 203 ms respectively, with the forge first each
time. The checkpoint push itself took 6.03 s and 201 ms respectively.
It still writes a complete pack. These timings include SSH setup on
a shared host. Single observations are noisy. Cloud latency will differ.

## Project a month

The 31 UTC days from November 17 through December 17, 2026 contain
2,148 first-parent commits. A landing can include multiple commits.
Use a range of advance counts when planning.

```sh
git log --first-parent --format=%ct 76cd8d67a
```

Start with a fresh import. For each day count all commits since the
start of the window through the end of the day. Divide by the assumed
commits per advance and then by 65, rounding down to count complete
checkpoints so far. Assume one main series and 101,000,000 bytes per
complete pack. Count the initial pack and each checkpoint once for
a persistent vault. A fresh vault every day would pull the initial
pack and all accumulated checkpoints again each day.

| Commits per advance | Checkpoints | Persistent vault | Daily fresh vaults |
|---|---:|---:|---:|
| 1 | 33 | 3.2 GiB | 29.1 GiB |
| 2 | 16 | 1.6 GiB | 15.2 GiB |

These are **complete pack bodies only**. In the first scenario the
31 daily counts sum to 278 checkpoints. The next 31 days with no
changes would use 99.1 GiB for those bodies with daily fresh vaults
and zero with the persistent vault. Both cases still transfer
metadata, object names and SSH framing. Budget separately for
increments, reports, other branches, growing packs and any vault
replacement. Monitor export sizes even on days with no new objects.

Twenty full clones a day at 101 MB each add 58.3 GiB over 31 days.
At the [example rate](production-budget.example.json) of $0.12/GiB,
these clones and 3.2 GiB of complete backup packs cost about $7.38.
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
Use the same vault throughout the sequence. Record the received and
reused object bytes in each publication receipt.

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
backing up the first private submission, repeat the pull once. Then
[prepare the candidate](../td-forge/OPERATOR.md#pick-one-item), save
its bundle and verify it with `git bundle verify` against the clone.
For the checkpoint test, push one empty commit at a time with
`git commit --allow-empty -m "Advance $i"` in `work` for each `i` from
2 to 65. Fetch and save the topic ref again at 64 and 65 and take
a new backup at each point. At 65 repeat the pull once, then pull
into a separate empty vault for comparison. Stop all test services
and compare the latest persistent vault copy to a [fresh
restore](BACKUP.md#restore-on-an-isolated-machine) before discarding
the test directory.
