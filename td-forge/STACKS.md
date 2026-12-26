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

What a PR sits on, its candidate and its page are in
[DESIGN.md](DESIGN.md#stacks). A PR on another is reviewed and checked
once it is on main; what follows is about doing so before.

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
approval. A push puts it back, as does a retry that passes of a check that
failed by chance. Main moving does not.

If two PRs in a row fail alone on the same main, main itself may be
broken. The forge then pauses automatic landing and says so, rather than
return the whole line. The owner resumes.

### A PR that changes the check tool

A check runs the td-builder of its AGAINST ("The check tool"), so main's
tip judges a whole group, and a PR after one that changes a rule would
escape the new rule. So a PR that changes the tool is the last of its
group. `auto-land.policy`, whose one line is the switch today, gets lines
`tool P` that name the paths; a test in the builder holds them to what
td-builder is compiled from.

Such a PR may be unable to pass at all, when main's tool pins what it
changes (issue 1062). It then goes to the owner, not to its author: "This
PR changes the check tool". Landing it without checks stays the owner's
decision. The second result from the PR's own tool, which the issue asks
for, is not part of this design.

## Pages and commands

- The **PR page** links the PRs below and above and says "Lands after
  BRANCH" where that holds, and "Failed with BRANCH and 2 others; checking
  fewer" or "Failed on its own" after a failure.

## Bounds

- A new branch must meet a tip of main within 64 commits, those of the PRs
  below included ("Where a branch meets main").

## Increments

Each lands with its tests and amends the sections named.

- **Narrowing by halves**, the pause on a broken main and the `tool`
  lines. A line the forge does not know turns automatic landing off, so
  main's file has them only once the forge that reads them is deployed.
  Tests: the table, for each position of the bad PR; a failure that does
  not repeat. Amends "A group", "Landing policy" and "The check tool".
- **Reviews of an upper PR.** Tests: only its own commits are the change;
  a review survives a clean replay and not a changed source base. Amends
  "Agents' reviews".
- **Stacks in the line and in groups.** Tests: a stack's order; a member
  left out takes those on top of it along; nothing lands before the PR
  below. Amends "The line" and "A group".
