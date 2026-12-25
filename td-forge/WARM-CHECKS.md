# Checks from the branch, on main's disk

`DESIGN.md` ("Optional ready runner", "Disposable td guests")
states what the code does today; each increment below amends it.

## The provenance rule

Every PR comes from a trusted, authenticated agent. So this design guards
against accidents, not against a hostile branch: what a branch's code
writes in its own guest is its own affair, what a check that did not pass
leaves is never read again, and no verdict comes from an earlier run. The
Cargo libraries a run compiles (`BUILD-CACHE.md`, "Compiled libraries") are
its own too: it makes their directory empty, and no later run reads it.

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

The cache is a disk of its own, which needs a third disk option in td-vmm.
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
the tree that was checked. Before each check it fetches main. The waiting
or landed disk whose tree is nearest to main's tip, among the tip's last 64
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

A kept disk carries outputs, never verdicts. Forge mode (`CHECKS.md`,
"Forge mode") answers no check from an earlier pass, so every selected
check runs, on outputs that need no rebuild.

There is no separate incremental check of what main's move affects. The
landing line checks a group once, on the main it lands on (`DESIGN.md`, "A
group").

## A wrong output does not live for ever

Recipe outputs are keyed by their inputs, so an output that came out wrong
would be found again by every later check. Therefore:

- Once a week, when no job waits, a machine checks main's tip from an empty
  cache disk and compares each recipe output's digest and each check's
  verdict with those of the landed disk. The clean disk replaces the landed
  one. A difference goes on the queue page with the recipe or check, and to
  the worker's log.
- `td-forge worker forget-disk` drops the landed and the waiting disks, so
  that the next check is a clean one. `td-forge worker clean-check` runs
  the weekly check now.

A job that arrives stops a clean check.

## Space

The cache disk is a file system of 24 GiB, which bounds what one can take.
Above 18 GiB in use, the guest first removes the outputs that no check used
for longest. Clones share unchanged blocks.

A check starts only with 32 GiB free. For that the worker removes, in
this order and only as far as needed:

1. system images and guests that neither the enrollment nor main uses;
2. downloaded files unused for 30 days;
3. waiting disks, the oldest first;
4. the landed disk.

With 130 GB free a machine keeps all of it, with 60 GB the landed
disk and the waiting disks that fit.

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
3. **The landed disk.** td-vmm's third disk, then recipe outputs, then
   Cargo targets, which stay only if a measurement shows the gain.
4. **The guest from the branch.** `check-guest`, the second boot and the
   `fail` with the console's end. It follows the landed disk: without one,
   each check would build the kernel to learn that it is the same.
5. **The clean check of main** and the two commands.

| Case | Without | With | Basis |
| --- | --- | --- | --- |
| New pin or lock | a setup of the machine by hand | a download, once for each machine | estimate |
| All recipe checks | 136 min | 32 min, from the landed disk | measured |
| The kernel's build, unchanged | 55–79 min | 16 s | measured |
| Cargo tests of everything | 65 min | not known | to be measured |
| A changed guest | a setup by hand | its build and one more boot | estimate |
