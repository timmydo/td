# Stacked pull requests and one check for several

A design for what is left to build. What the forge does today is in
`DESIGN.md`; where the two disagree, `DESIGN.md` holds. Each increment
moves what it builds into `DESIGN.md`, `OPERATOR.md` and `DEVELOPMENT.md`;
the last one deletes this document.

An agent goes on working while its pull request waits, by putting the next
one on top. Approved PRs stand in one line, and one full check covers
several of them.

## What people see

**A stack is plain Git.** A branch that contains another open PR's tip
sits on that PR. Nobody declares it. Its page shows its own commits, names
the PR below, and says "Lands after BRANCH". It is reviewed and approved
for its own commits. When the PR below changes or lands, the forge replays
the upper one by itself. Where that does not come out clean, the page says
"Conflicts with BRANCH" with the files, and the author rebases.

**The line.** PRs under a [standing approval](DESIGN.md#standing-approval)
form one line, oldest push first, a stack from its bottom. The queue shows
it in that order. On each the owner has **Move to front**, which brings
the PRs below along, and **Hold**, which keeps it out until released.

**One check.** When a builder is free, the forge puts the first PRs of the
line together as they would land and checks the result once. A pass lands
them all, in order. After a failure the forge checks smaller groups: the
good ones land, and the bad one goes back to its author. A PR approved
while a check runs joins the next one.

**By hand.** The owner can still land a PR on its own passed checks, or
without checks. While a group is being checked, the form says what that
costs: "3 PRs have been checked together for 50 minutes. Landing this one
starts that check over." Moving the PR to the front does not. A PR on top
of another cannot be landed by hand before the one below.

## Stacks

### What a PR sits on

The forge decides this when it prepares a PR. It walks back from the tip,
as "Commit series" does, until it meets main. The first commit below the
tip that was ever pushed as the tip of another PR is the boundary:

| That other PR | Then |
| --- | --- |
| is open | this one sits on it, at its current version |
| has landed, in this or a later version, and main still has it | this one goes on main |
| was closed without landing | no boundary; the walk goes on |

The PR's own commits are those after the boundary, or after main where
there is none. A draft is never a PR below. A branch name used again after
a landing or deletion is another PR.

Earlier tips count because an agent often amends the lower PR while the
upper one still holds its old commits. If each of two PRs contains a tip
of the other, a current tip beats an earlier one, and otherwise the older
push is below, so a stack never forms a circle. Of two branches with the
same tip neither is below; once one lands, the other is `empty`.

A push can also open a PR at a commit that another PR already holds. So
each new tip is looked up once in every other open PR, and one that holds
it is prepared again.

### The candidate

A candidate goes on a commit, its `against`, which today is always main's
tip. For a PR on another it becomes the result of the lower one's current
candidate. The row also names that candidate and main's tip under the
stack. Then:

- the PR page shows the PR's own changes as it is, since it compares
  `against` with the result;
- nothing lands early: approval and landing require main's tip to be
  `against` ("Approval", "Local landing"). Reading, reviewing and the
  standing approval require the same today; they accept a candidate whose
  main and lower candidate are current;
- a PR is displaced when main or the candidate below is. A pass prepares
  the bottom first and then what sits on it.

The replay takes only the commits after the boundary, starting from the
boundary's tree, as it does after a landed prefix ("Local landing
preview"). That one rule covers a PR below that was amended, that landed
under new commit IDs, or that landed as it was. A replay changes no
branch: the upper branch holds the old lower commits until its author
rebases.

A replay needs its target as a verified snapshot, and an unlanded result
is in none. The forge builds that pack as a rebuilding landing does and
keeps it as a cache beside the branch indexes.

| Event below | The upper PR |
| --- | --- |
| pushed, amended or rebased | is replayed onto the new version |
| landed, by any way | is prepared on main, with its own commits only |
| sent back, deferred, in conflict | waits; its last page stays readable |
| branch deleted, not landed | takes over the commits it still holds |

In the last case the approval and reviews did not cover those commits, so
both are asked for again. The page says "BRANCH was closed; its 3 commits
are now part of this PR". To drop them, the author rebases.

### Approval of an upper PR

A standing approval of an upper PR covers its own commits, never those
below, which wait for an approval of their own. It survives every clean
replay, merged by lines or not, as it does when main moves. A later push
is weighed as today.

Two rules of the weighing cannot stay as they are for such a PR:

- **"Any candidate asks if main no longer contains the approved base."**
  That base is an unlanded result, which main never gets once anything
  below is replayed, so every such approval would ask. The rule applies to
  main's tip under the stack instead. What changed below since is told
  file by file, since the approval's record names the old side of every
  file the approved change touches.
- **"The policy is main's, read at the candidate's base."** That base may
  hold an unlanded `auto-land.policy`. It is read from main's tip under
  the stack.

### Agents' reviews of an upper PR

A review covers the same push replayed cleanly with the same source base
("Agents' reviews"). The source base is the boundary, so by the existing
rule a review survives an amended or landed PR below. One is asked for
again when a replay merged lines, as today, and when the source base
changes, which is new: the forge asks only at a push's first preparation.

The reviewer's MAIN is the candidate's `against`, so its comparison holds
only the PR's own commits. The bundle starts at main's tip, because the
reviewer does not have the commits below, and the reviewer program sets
its `main` only after fetching it. The prompt says that the commits below
are context and not under review.

## The line

A PR is in the line while its branch has a standing approval, the current
candidate is `minor`, no review holds it, it is not on hold, and the PR
below, if any, has landed or is in the line too. Also:

- It waits for a review that is `wanted` or `reviewing`. A review takes
  minutes, and one that says `wait` would waste a check of hours. With no
  reviewer online, or after two failed runs, it does not wait.
- Its place is by its current push, so a PR that keeps changing goes to
  the end and does not keep the others back.

Hold and front belong to the standing approval and end with it. Pausing
automatic landing starts no new group. It no longer ends a running check;
if the group still holds when landing resumes, it lands. An agent's
approval puts nothing in the line.

## A group

### What goes in

A group is put together when a builder takes it, so a PR can join until
then. The forge goes down the line and replays each PR onto the result of
the one before. A PR that conflicts there, and those on top of it, are
left for the next group. The group ends at eight PRs, where one more would
pass the limits of one series, or after a PR that changes the check tool
(below). While a failure is narrowed it is smaller (below).

A builder takes result checks first, then a group, then the full check of
a PR outside the line, oldest push first. A PR on top of another gets no
full check outside a group: it is checked with the lower one, or on main
once that has landed. An approved PR whose own checks passed on the exact
tree and main lands as today, but only while no group is open.

### What the check binds

The worker needs no change. The job is a `full` check that names the last
PR as its branch, main's tip as AGAINST and the group's result and tree.
`ready` then selects by everything the group changes and reads every
commit's record, so the PRs need no result check of their own.

The key is the SHA-256 of a tag, the store, its epoch, the policy version
and suite, main's tip, the group's tree and, for each PR in order, its
revision, source base and last commit. This replaces the exact candidate
check of "Standing approval", which each landing starts over.

### While it runs

The group *holds* while every PR of it that has not landed is still in the
line with the same push and source base, and main is where the group
started or has since taken only the group's next PRs, each with the tree
the group has at that step.

The check runs on for as long as the group holds. New approvals, pushes of
other PRs and changes of order do not end it, nor does the owner landing
the group's next PR by hand.

Once it does not hold, nothing could land on its pass. The next landing
pass ends the check as `canceled`, not as lost, and the line forms a new
group. That happens when a PR of the group is pushed, held, sent back,
withdrawn or told to `wait`, and when main moves in any other way. A group
is never cut down to the PRs that are left: no check saw them without the
others. A follow-up to a PR that is being checked therefore belongs in a
PR on top of it.

### Landing

The PRs land one at a time, each in its own transaction as today. Before
the first, one snapshot must show that the whole group holds. Between two
of them the forge prepares only the next. The transaction checks the
group's pass, that the PR has the group's tree at that step, and what
`land_standing` checks now, and it advances the group. The approval
records attempt zero, as under an override, and the landing names the
group. `landing-log` says `group` where it says `override`.

One transaction for the whole group is possible but not proposed: it would
rewrite the landing's pack and series handling to close a gap of seconds.
Mirrors publish each landing in order ("Publish a landing"), so GitHub's
main passes through the steps within a group either way.

### Narrowing a failure

After a failed group of several PRs, the next group is the first half,
rounded up, of those still unlanded and unchanged. Each pass lands its
PRs, which shortens the rest. If the failed group ended with a PR that
changes the check tool, the next is all the others instead. A PR goes back
to its author when a group of it alone fails.

| PRs | Full checks if all are good | One is bad: it is found within | and the rest landed within |
| --- | --- | --- | --- |
| 1 | 1 | 1 | – |
| 2 | 1 | 3 | 3 |
| 4 | 1 | 4 | 5 |
| 8 | 1 | 5 | 6 |

The last PR left could be blamed without a check of its own, which saves
one run. It is not: once everything before it has passed, a flaky test may
well be the cause. So a flaky failure costs runs, but returns no PR unless
it also strikes the check of that PR alone.

A PR that went back leaves the line with those on top of it, keeping its
approval. A minor push puts it back, as does the owner approving it again,
which also repeats a check that failed by chance. Main moving does not.

If two PRs in a row fail alone on the same main, main itself may be
broken. The forge then pauses automatic landing and says so, rather than
return the whole line. The owner resumes.

### A PR that changes the check tool

A check runs the td-builder of its AGAINST ("The check tool"), so main's
tip judges a whole group, and a PR after one that changes a rule would
escape the new rule. So a PR that changes the tool is the last of its
group. A new directive of `auto-land.policy`, `tool P`, names the paths; a
test in the builder holds them to what td-builder is compiled from.

Such a PR may be unable to pass at all, when main's tool pins what it
changes (issue 1062). It then goes to the owner, not to its author: "This
PR changes the check tool". Landing it without checks stays the owner's
decision. The second result from the PR's own tool, which the issue asks
for, is not part of this design.

## When something breaks

- **A builder disappears.** The attempt is lost and claimed again ("Lost
  jobs"). An unchanged group has the same key, so the limit of two lost
  attempts holds.
- **The forge restarts.** The group, its pass and how many have landed are
  in the store. Landing goes on with the next PR if the group still holds.
- **Something intervenes between two landings**, such as a push to the
  next PR. The rest forms a new group. Main's tip is then a commit that
  was checked only as part of a group, until the next one passes.
- **A restored backup** has a new epoch, which ends groups as it ends
  standing approvals.

## Pages and commands

- The **queue** starts with the line. A bracket joins the PRs checked
  together, with one state and one log: "Checking together, 50 min". No
  page shows a group's ID.
- The **PR page** links the PRs below and above and says which holds:
  "Lands after BRANCH", "3rd in line", "Checking with BRANCH and 2
  others", "Passed; landing", "Failed with BRANCH and 2 others; checking
  fewer", "Failed on its own" or "On hold".
- **`checks`** keeps its fields and appends BELOW, the branch it sits on or
  `-`, and PLACE, its number in the line, `held` or `-`. FULL and its JOB
  are the group's while there is one. STATE gains `waits`, `in-line`,
  `landing` and `returned`.
- **`check-output`** of a group's job names its branches. A key that may
  write any of them may read it; today only the job's own branch counts.
- **`hold-landing`, `release-landing` and `front-landing REPO APPROVAL`**
  are the buttons' commands. `standing-approvals` lists the line in order.

## Store

Version 15 only adds. If a forge is updated between two increments, the
later one takes the next version.

- `pushed_tips` (tip, branch, revision): every tip pushed to a branch.
- `candidates`: `below`, the candidate it goes on, null for main; `main`,
  main's tip under the stack.
- `consents`: `held` and `front_ms`.
- `check_groups`: key, epoch, policy version, main, result, tree,
  committer, time, number of PRs, number landed, where the group left
  main, and `open`. At most one is open.
- `check_group_members` (group, position): candidate, revision, standing
  approval, and the tree at that step.
- `automatic_landings`: `checked_by`, the group, or null.

The check's attempt is stored under the last PR's revision, so jobs, logs,
reports and builders work unchanged.

## Bounds

- A group has at most eight PRs. At most eight unlanded PRs of a stack are
  prepared; one above them waits.
- One series' limits, 1,024 commits and 16 MiB of bodies, and the replay's
  and pack's limits hold for a whole group.
- A new branch must meet a tip of main within 64 commits, those of the PRs
  below included ("Where a branch meets main").
- A group must finish within a full check's 4 hours. It runs the union of
  its PRs' checks, not their sum.

## Increments

Each lands with its tests and amends the sections named.

- **A missing review record fails at once.** `ready --forge` runs all
  checks even when a commit's record is already refused. It stops there
  instead, so a missing trailer costs a group seconds. Tests: a bad record
  runs no check in forge mode. Amends `CHECKS.md` ("Forge mode").
- **The line.** Order, hold and front, in the queue and for today's exact
  checks and automatic landings. Tests: order across pushes; a held PR is
  neither checked nor landed; both marks end with the approval. Amends
  "Standing approval", "Private review CGI" and `OPERATOR.md`.
- **Groups** of independent PRs, in place of the exact candidate check.
  After a failure its PRs are checked one at a time. Tests: the landed
  trees are the checked ones; each event of "While it runs"; a restart
  after each landing; a pause; an override. Amends "Check scheduling",
  "Approval", "Standing approval", "Local landing", "Shared ready reports"
  and `DEVELOPMENT.md` ("Landing").
- **Narrowing by halves**, the pause on a broken main and the `tool`
  directive. An unknown directive turns automatic landing off, so main's
  file uses it only once the forge that knows it is deployed. Tests: the
  table, for each position of the bad PR; a failure that does not repeat.
  Amends "Landing policy" and "The check tool".
- **Stacks.** The boundary, the candidate on the one below and its page.
  Until the next two increments a stacked PR is reviewed and approved once
  it is on main. Tests: each row of both tables; reused names, circles and
  drafts; nothing lands before the PR below. Amends "Durable
  preparations", "Queue preparation" and `DEVELOPMENT.md` ("Push").
- **Reviews of an upper PR.** Tests: only its own commits are the change;
  a review survives a clean replay and not a changed source base. Amends
  "Agents' reviews".
- **Approvals of an upper PR**, and stacks in groups. Tests: an approval
  survives an amended PR below; an unlanded policy is never read; closing
  the PR below asks. Amends "Standing approval".

The incremental result check (`WARM-CHECKS.md`) finds a PR's earlier
report by the PR's own check key. Once groups exist it must also accept a
group's report for each PR in it.

## Questions for the owner

- **Should a PR that is not approved yet still get a full check when the
  line is empty?** Recommended: yes, as today. It gives early evidence,
  and the PR may land on it at once. The price is that a new approval can
  wait for that check to finish.
- **May main stand inside a group for a while if something intervenes
  between two landings?** Recommended: yes. It is rare, the next group is
  checked on top of it, and preventing it needs the single transaction
  described under "Landing".
