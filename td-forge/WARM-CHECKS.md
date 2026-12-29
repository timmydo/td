# Checks from the branch, on main's disk

`DESIGN.md` ("Optional ready runner", "Disposable td guests")
states what the code does today; each increment below amends it.

## The provenance rule

Every PR comes from a trusted, authenticated agent. So this design guards
against accidents, not against a hostile branch: what a branch's code
writes in its own guest is its own affair, and of a check that did not pass
only its answers for single steps are used again, never its files. The
Cargo libraries a run compiles (`BUILD-CACHE.md`, "Compiled libraries") are
its own too: it makes their directory empty, and no later run reads it.
A step that passed before is run again only when something it reads has
changed ("Reused passes").

## What a check runs on

| Part | Comes from |
| --- | --- |
| The worker and the monitor (td-vmm), on the host | main |
| PID 1 and the adapter in the guest (td-forge) | the worker's own program |
| The check tool (td-builder) | the main commit checked against |
| The guest's kernel, programs and Rust toolchain | the branch |
| Pinned sources and crates | the branch's pins and locks, by SHA-256 |
| Recipe and Cargo outputs to start from | the latest landed main's disk |

A branch's own td-vmm is tested by its tests and runs no check.

The suite is the SHA-256 of `check-suite.txt`, which
states these rules and names no digest. The owner approves it once with
`protect-main`. A new kernel, Rust release or pin then needs no new kit,
suite, approval or update of a machine.

## Pinned files

Before the guest starts, the worker reads the branch's source pins, build
root lock and Cargo locks as text from its commit, and runs nothing of the
branch. A file the machine's snapshot lacks is downloaded, checked against
its SHA-256, kept by it and put on the job's disk. A recipe whose lock
moved gets its whole crate set in place of the snapshot's. So a new pin
or lock asks nothing of the operator, and the guest stays offline. Where a
file cannot be had, only the check that needs it fails, and the output
names the file, the URL and why.

## Disks

| Disk | Holds | Life |
| --- | --- | --- |
| System | the guest: kernel beside it, programs, Rust | a private clone for each boot |
| Job | bundle, Git objects, claim, downloaded files, reply | one check |
| Cache | recipe outputs, Cargo targets, checkout, fetched sources | clone of the landed disk; kept after a full pass |

The cache is a disk of its own, td-vmm's `--data-disk-rw`. It holds the
recipe outputs today; the checkout and the Cargo targets follow if a
measurement shows the gain.
The system disk holds PID 1 and is never kept, so nothing a branch wrote
starts the next guest. The host never mounts a disk a guest has used.

The checkout lies at one path on the cache disk, so an unchanged file
keeps its time and Cargo its output. A check removes the Git index, which
branch code could write, and rebuilds it by content before checking out;
it deletes untracked files outside the target directories. Where the clock
is behind the disk's newest file, the targets go too.

## The guest from the branch

A recipe, `check-guest`, has as output what a check boots: the kernel, the
programs of `/bin` with their libraries, and the Rust toolchain. It leaves
out td-forge, which changes often and comes from the worker. Its output
path is the guest's identity.

1. The check boots the guest of the landed main and evaluates the branch's
   `check-guest`. With the same identity the check goes on in that boot.
2. Otherwise that guest builds it, from the cache disk, and writes it with
   length and SHA-256 to a reserved part of the job's disk. The worker
   verifies the frame, keeps the guest under its identity and boots a
   second time, for the check.
3. A second guest that does not start, or ends without its completion mark,
   is the branch's `fail`: main's guest just ran on the same machine. The
   output says "the branch's kernel or guest did not complete" and ends
   with the console's last lines.

A guest that does not build fails the check in the first boot, with the
build's log. The next check starts from main's again. Main's guest changes
only when a branch lands. The kit from enrollment is the first guest, and
the one used where no other is kept.

## The landed disk

After a full pass the worker keeps the cache disk aside as *waiting*, under
the tree that was checked, at most four of them. Before each check it looks
at the main the check is against. The waiting
or landed disk whose tree is nearest to it, among its last 64
first parents, becomes the landed disk, and older ones go. This settles:

- **Two checks race to land.** Both wait, each under its tree. Main names
  the one that landed.
- **A group.** Its tree is main's once its last branch has landed. Until
  then the older landed disk serves.
- **Main got a tree nobody checked**, as after a clean replay. The older
  disk serves, and the next check builds the difference.
- **A second machine** keeps only its own disks. It builds what others
  landed since its last one. Nothing is copied between machines.
- **None fits.** The check starts from an empty disk, slower and correct.

A result check, a failed check and a stopped one keep nothing.

### Verdicts in the guest

A kept disk carries outputs, never verdicts. Those the worker keeps itself
("Reused passes") and puts beside the branch's checkout. Forge mode
(`CHECKS.md`, "Forge mode") answers a check from them and from nothing else.

There is no separate incremental check of what main's move affects. The
landing line checks a group once, on the main it lands on (`DESIGN.md`, "A
group").

## Reused passes

The trusted builder keys a step by all it reads: a crate's tests or clippy
as `CHECKS.md` ("Reused passes") says, a recipe check by its memo key. The
key names no commit, so the pass of one branch answers for another, for the
group they land in and for main. The worker holds one list for its machine,
`SCRATCH/passes/list`:

- It lends the passes to each full check, on the job's disk. The guest sends
  back one line for each step that ran, `pass KEY` or `fail KEY`.
- The answers of a check count once its report is the answer to the job. A
  check that was stopped, or that had no verdict, adds nothing. A red check
  adds the steps that passed in it.
- A failure is never lent, and a step that failed once is run by every later
  check for as long as its inputs are the same, whatever it answered before
  or since.
- No check gets any while a clean check of main that had the machine to itself
  has ended without a verdict and none has passed since (below).
- The second and each later attempt at a check gets an empty list and runs
  everything, as a person who asks for a retry wants to see it run. The one
  exception is the forge's own second run of a red check (`DESIGN.md`, "A
  second run"): the machine that ran the first run lends its list, which has no
  pass for what failed in it.
- The list holds for one state of the machine: the guest's image, kernel
  and monitor, the worker's program and the suite. With another of these it
  starts empty. It keeps the newest 16384 answers.
- Two machines keep a list each and tell each other nothing. A lost list,
  like a lost disk, costs one check's time.

What was reused stands in the output, a line for each step with the commit
whose check passed it, and is counted in the report. What always runs is
listed in `CHECKS.md`.

A recipe check that is not run builds nothing, so the disk a landing leaves
can lack that check's outputs. The next check that needs them builds them.

### Flaky tests

A test that fails now and then can pass once and then be reused, so fewer
runs see it fail. It is found in four ways. Each change of anything it
reads runs it again. A failure on inputs that had passed before is counted
as `contradicted` in the worker's log, and the step then runs in every check
until its inputs change. A red check that passes on its second run names it on
the PR's page and files an issue. The clean check of main runs all of them and
shows such a failure on the queue page.

## A wrong output does not live for ever

Recipe outputs are keyed by their inputs, so an output that came out wrong
would be found again by every later check. Therefore:

- A disk's outputs live for seven days at most: then the next check starts
  from an empty disk. The clean check takes that off the PRs.
- A person who wants an empty start sooner removes `SCRATCH/landed`, or
  `SCRATCH/clean` for a clean check at the next idle time.

### The clean check

Reused passes and kept outputs rest on their keys. A clean check looks
behind them: it runs every check on main's tip, as if every file had changed
(`ready --all`), from an empty disk and with an empty list of passes. Each
crate's tests run twice, with the files the crate names and on the whole
checkout, and must count the same (`CHECKS.md`, "What a step sees"). It takes
main as it is, also where the last commit has no `Checks:` line, is a merge or
took `AGENTS.md` over its budget.

- It is due six days after one that passed and a day after one that failed.
  A machine starts it once none of its slots has had a job for ten minutes.
  One slot runs it, and goes on asking the forge for work.
- A job for any slot of the machine stops it. It has then found nothing, and
  is tried again at the next idle time. One that ended without a verdict for
  another reason is tried again after six hours.
- It cannot fail to come on a busy machine. Fourteen days after the last one
  that passed, or after the worker first looked, the next one has the machine
  to itself. The forge gives the machine's full slots nothing more, and the
  check starts when the jobs they had have ended, or after five hours, since
  a slot may wait for a person. Its small slot goes on with result checks and
  documents-only checks, and so does a retry that a person starts. Another
  machine takes the full checks, or they wait. The queue page says so.
- If one that had the machine to itself fails, the next has it a day later.
- If it ends without a verdict, as at the guest's limit of four hours or with
  the worker itself, no pass is reused on that machine until a clean check
  passes. The page says that too. It is tried again every day. Only a worker
  that is disabled meanwhile leaves things as they were.
- Its answers go into the list of passes like those of any check: a step that
  fails though an earlier check had passed it is not reused again until its
  inputs change.
- The worker tells the forge the commit, whether it passed, the names of the
  steps that failed and how many of them had passed before. The queue page
  shows one that failed until a later one passes, the page of builders also
  one that passed.
- One that passed leaves its disk as main's landed one.

It decides nothing: main has landed, and a red one holds back no PR. Its
report stays with the worker, whose log names the digest.

## Space

The cache disk is a sparse file system of 64 GiB, as a build's scratch lies
on it too and a full one would fail the check. After each check the guest
removes the outputs that no target's last build needed. One that then
takes more than 32 GiB of the host is not kept. Clones share unchanged
blocks.

A check starts only with 32 GiB free. For that the worker removes, in
this order and only as far as needed:

1. build folders of landed branches, in the clones that the worker is given
   (`DESIGN.md`, "Room on the disk");
2. system images and guests that neither the enrollment nor main uses;
3. downloaded files unused for 30 days;
4. waiting disks, the oldest first;
5. the landed disk.

The kept disks and the guest's image lie beside those 32 GiB. With 130 GB
free a machine keeps all of it, with 60 GB the landed
disk and the waiting disks that fit. One with less than 32 GiB beside its
landed disk gives that disk up before each check and never starts from one.

A machine still below 32 GiB takes no job. It says so with each poll, and
the queue page shows, for example, "td-devbox2 takes no checks: 9 GB free,
32 needed". A check whose disk fills nonetheless
ends without a verdict and goes back to the queue, never as a `fail`.

## Fitting the packaged worker

The worker runs as a service from the server image. It then needs from the
machine only `/bin`, KVM and private storage. With `check-guest` the kit
and the toolchain no longer come from the machine. td-vmm enters that image
beside td-forge.

## Increments

Each lands with its tests and amends the sections of `DESIGN.md` and
`OPERATOR.md` it changes.

1. **Pinned files and the suite rule.** Ends the machine setup for new pins.
   The guest, with the Rust that runs Cargo, stays the kit's.
2. **Space.** Done: the removals, the minimum, and the machine's state on
   the queue page. The images of guests from a branch follow with
   increment 4.
3. **The landed disk.** Done for recipe outputs, on td-vmm's third disk.
   Cargo targets follow only if a measurement shows the gain. Compiling
   takes 21–27 minutes of a check's Cargo tests of the workspace.
4. **The guest from the branch.** `check-guest`, the second boot and the
   `fail` with the console's end. It follows the landed disk: without one,
   each check would build the kernel to learn that it is the same.
5. **The clean check of main.** Done.

| Case | Without | With | Basis |
| --- | --- | --- | --- |
| New pin or lock | a setup of the machine by hand | a download, once for each machine | estimate |
| All recipe checks | 136 min | 32 min, from the landed disk | measured on a host |
| A leaf crate's whole check | 164 min | 91 min | measured, below |
| The kernel's check, unchanged | 96 min | 69 s | measured, below |
| Cargo tests of everything | 65 min | not known | to be measured |
| A changed guest | a setup by hand | its build and one more boot | estimate |

One commit that adds a comment to `td-txt`, checked twice in a guest of 8
CPUs and 16 GiB on a machine that other work loaded, first from an empty
disk and then from the one that check left. In the second, all 55 build
steps were found on the disk. The load average is the host's.

| Minutes | Empty disk, load 5–38 | Landed disk, load 5–60 |
| --- | --- | --- |
| Whole check | 164 | 91 |
| Cargo tests, clippy and format | 38 | 40 |
| Tools: stage0, evaluator, recipe programs | 30 | 27 |
| Gates and recipe checks | 96 | 24 |
| – the kernel's check | 96 | 1 |
| – the Rust toolchain's | 34 | 24 |

In both checks 18 minutes of the toolchain's were three programs that it
compiled apart from the other recipes; it now builds them as recipes, so
the kept disk holds them too. The tools were compiled with one job each,
and now borrow idle memory (`CHECKS.md`, "Host preparation and sandbox
gates"). Neither is in the table. The kept disk took 5.7 GB, and the three
disks of the first check 10.7 GB at their end.

Not measured: a check that starts from main's disk and changes a leaf
crate. It also builds that crate's recipes and those that use it. Nor was
a check of every crate and recipe, whose disks take more.
