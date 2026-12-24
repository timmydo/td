# Stacked pull requests

A design for what is left to build. What the forge does today is in
`DESIGN.md`; where the two disagree, `DESIGN.md` holds. Each increment
moves what it builds into `DESIGN.md`, `OPERATOR.md` and `DEVELOPMENT.md`;
the last one deletes this document.

An agent goes on working while its pull request waits, by putting the next
one on top. Approved PRs already stand in one line, and one full check
covers several of them; what is left there is to find a bad one sooner.

## What people see

**A stack is plain Git.** A branch that contains another open PR's tip
sits on that PR. Nobody declares it. Its page shows its own commits, names
the PR below, and says "Lands after BRANCH". It is reviewed and approved
for its own commits. When the PR below changes or lands, the forge replays
the upper one by itself. Where that does not come out clean, the page says
"Conflicts with BRANCH" with the files, and the author rebases.

**A stack in the line.** PRs under a standing approval form [one
line](DESIGN.md#the-line). A stack stands in it from its bottom, and
**Move to front** brings the PRs below along. A PR whose check failed, or
ended twice without a result, leaves the line and keeps back only the PRs
on top of it. Its page says so, and a retry or a new push puts it back.

**After a failure** the forge checks smaller groups: the good ones land,
and the bad one goes back to its author.

**By hand.** A PR on top of another cannot be landed by hand before the
one below.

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

## The line and a group

[The line](DESIGN.md#the-line) orders what goes into [a
group](DESIGN.md#a-group). A PR on another is in the line only while the
PR below has landed or is in it too. One that is left out of a group takes
those on top of it along. A PR on top of another gets no full check
outside a group: it is checked with the lower one, or on main once that
has landed. A follow-up to a PR that is being checked belongs in a PR on
top of it, since a push to the PR itself starts the check over.

### Narrowing a failure

After a failed group each of its PRs is checked by itself today, which for
eight takes nine checks. Instead, the next group is the first half,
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

## Pages and commands

- The **PR page** links the PRs below and above and says "Lands after
  BRANCH" where that holds, and "Failed with BRANCH and 2 others; checking
  fewer" or "Failed on its own" after a failure.
- **`checks`** appends BELOW, the branch it sits on or `-`.

## Store

The tables and columns only add. If a forge was updated since the last
increment, the next one takes the next version.

- `pushed_tips` (tip, branch, revision): every tip pushed to a branch.
- `candidates`: `below`, the candidate it goes on, null for main; `main`,
  main's tip under the stack.

## Bounds

- At most eight unlanded PRs of a stack are prepared; one above them
  waits.
- A new branch must meet a tip of main within 64 commits, those of the PRs
  below included ("Where a branch meets main").

## Increments

Each lands with its tests and amends the sections named.

- **Narrowing by halves**, the pause on a broken main and the `tool`
  directive. An unknown directive turns automatic landing off, so main's
  file uses it only once the forge that knows it is deployed. Tests: the
  table, for each position of the bad PR; a failure that does not repeat.
  Amends "A group", "Landing policy" and "The check tool".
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
report by the PR's own check key. It must also accept a group's report for
each PR in it.
