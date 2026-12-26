# Finding a bad pull request in a group

A design for what is left to build of [stacks](DESIGN.md#stacks) and
[groups](DESIGN.md#a-group). What the forge does today is in `DESIGN.md`;
where the two disagree, `DESIGN.md` holds. Each increment moves what it
builds there and into `OPERATOR.md`; the last one deletes this document.

Approved PRs stand in one line, and one full check covers several of them.
When that fails, each of them is checked by itself. What is left is to find
the bad one sooner.

## Narrowing a failure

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

The **PR page** says "Failed with BRANCH and 2 others; checking fewer" or
"Failed on its own" after a failure.

Tests: the table, for each position of the bad PR; a failure that does not
repeat. Amends "A group" and "Landing policy".

## A PR that changes the check tool

A check runs the td-builder of its AGAINST ("The check tool"), so main's
tip judges a whole group, and a PR after one that changes a rule would
escape the new rule. So a PR that changes the tool is the last of its
group. `auto-land.policy`, whose one line is the switch today, gets lines
`tool P` that name the paths; a test in the builder holds them to what
td-builder is compiled from. A line the forge does not know turns automatic
landing off, so main's file has them only once the forge that reads them is
deployed.

Such a PR may be unable to pass at all, when main's tool pins what it
changes (issue 1062). It then goes to the owner, not to its author: "This
PR changes the check tool". Landing it without checks stays the owner's
decision. The second result from the PR's own tool, which the issue asks
for, is not part of this design.

Amends "Landing policy" and "The check tool".
