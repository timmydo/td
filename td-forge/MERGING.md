# Merging a pull request with main

What happens when a pull request and main changed the same lines. The
owner has approved this design. Its first part, the merge by lines
without a model, is built and described in `DESIGN.md` ("Merging by
lines"); the rest is not. "Standing approval", its verdicts and the
policy below are `DESIGN.md`'s terms. Where this file and
`td-forge/DESIGN.md` disagree, `DESIGN.md` holds. The content moves there
and into `td-forge/OPERATOR.md` as it lands, and this file goes with the
last part.

## The problem

Landing replays each commit and merges by lines a file that main changed
too. It stops where the two edits overlap or adjoin. An agent then
rebases by hand, if one is still around and notices.

Shared files are the ordinary case in td. In the seven days before this
was written, `builder/allocation-debt.tsv` was changed by 109 commits on
main, `td-forge/DESIGN.md` by 94 and `builder/src/affected.rs` by 46.
Two branches open at once usually share one of them.

A merge by lines knows only where text sits. It accepts two edits that contradict each other in
different places: a function renamed on main and called by its old name
in the branch, a rule stated twice in a document, a constant bumped on
both sides. The checks on the merged result are what catches those. The
owner chose that over an agent reading every clean merge: a clean merge
needs no model, no budget and no new approval. An agent takes the real
overlaps, where it can read what each side was for.

## The merge

The forge does the mechanical part and owns the result. The models only
return text. The whole branch is merged, one commit at a time, each onto
the finished result of the one before:

1. **Draft.** The forge replays the commit as landing does. Changes that
   overlap or adjoin form a numbered *conflict region*. A commit without
   one needs no model.
2. **Resolve.** The first model gets the commit's message and changes,
   main's changes to the shared files with the messages behind them, and
   the draft around each change of either side. It returns the text for
   every region, and may edit a clean draft, since that is where
   contradictions hide. Such an edit names a file, the exact text to
   replace, which must occur once, and the new text.
3. **Review.** When every commit is done, a second model gets the same
   input and the results, without the first one's explanation. If it
   objects, the first model gets one round of corrections and the second
   looks again.
4. **Record.** The forge writes the commits and records them as a push
   of the branch by the merge agent, if the branch and main are still
   where the merge began. Otherwise it discards the work.

The forge then prepares and checks it like any other push. If a check
fails, nothing retries: the PR says so, as for any failed check.

The history stays linear: the PR is rebased, never joined by a merge
commit, which the forge refuses. Authors are kept. The branch as it was
stays readable, linked from the PR and kept as long as the PR is.

### Bounds

The files that conflict most are large: `builder/src/affected.rs` has
18,000 lines. The draft therefore keeps the bounds of the merge by lines,
above those of the comparison pages. The models never get a whole file, only the changes with the lines around them. One input
is at most 256 KiB, as for the advisory review. If main's messages do
not fit, the newest are kept and the input says how many are missing. If
the changes do not fit, there is no merge.

### What an edit may touch

Only the files a standing approval would let a later push touch: those
the PR changed, and their documents and tests. Every other file is
main's, byte for byte. The forge refuses anything else.

### The record in git

A commit the models changed gets a paragraph in its message, above the
trailers: which files, what main had changed, how the two were combined,
and what the second model found. The forge wraps it at 72 columns, cuts
it at 2 KiB, drops control characters and refuses a line that could be
read as a trailer.

The second model is named in a trailer of its own,
`Merge-reviewed-by:`. It read the merge, not the commit, so it must not
stand in for the commit's `Reviewed-by:`, which the record check still
wants from the author.

## When it does not merge

The forge leaves the branch as it was when

- a model says the two sides want different things, so that choosing is
  a decision;
- the resolution needs a file it may not touch;
- the second model still objects after the corrections;
- a file is not text or past the bounds, was added on both sides, was
  deleted or changed mode on one, or is a directory on the other;
- only part of the branch is selected for landing;
- the budget or the time runs out.

The PR then says "Could not merge with main", with the reason and the
files. The reason is the model's text: bounded, escaped, and shown as
its claim.

## What the owner sees

A merged PR says "Merged with main by an agent" and shows the
resolution: how the result differs from the forge's own draft, and each
conflict region with both sides beside the result. Main's changes and
the PR's unaltered ones are left out.

## Landing it under a standing approval

A standing approval covers the forge's own clean merges. A merge an agent
made is a push of the branch, though: the approval sends every file that
main changed too back to the owner (`moved`), and weighs whole any commit
that is not exactly an approved one. Both rules would refuse every such
merge.

So the forge weighs a merge when it writes it, while it holds both sides
and its own draft, and stores the count with the version:

- Lines that differ from the draft count as added or removed.
- In a conflict region every line counts: both sides' and the result's.
  There is nothing to compare a resolution with, so none of it is free.
- The counts of all commits add up. What one adds and another removes
  counts twice.
- The count of the version it merged is added. That version is the
  approved one, which counts nothing, or one the standing approval found
  minor. This covers a small push after the approval and an earlier
  merge. Any other version leaves the merged one to the owner.

The total stands against the policy's limit. How a line counts, and
every other rule of a standing approval, stay as they are and hold for
each shared file and each file edited. A protected file in which an agent
resolved or edited anything asks the owner.

The exception holds for one exact version, recorded by the merge agent,
for which the forge holds the second model's review without an open
objection. A push by anyone after it is weighed by the ordinary rules,
and so usually asks. A rebase by hand is weighed as it is today.

Comparing with the draft, rather than asking whether each line exists on
some side, is what catches a line that moved, one that was repeated and
a deletion that was undone.

The three files under "The problem" are all protected. A PR whose edits
overlap main's in one still comes back to the owner, who then reads only
the resolution. The merge saves the rebase there, not the click.

What remains is a contradiction that both models and the checks miss, in
an unprotected file and within the limit. It lands unseen.

## When it runs

Main moves often, and merging every open PR after each landing would be
waste. A merge starts when a PR's preparation stops on a conflict and

- the owner presses "Merge with main"; or
- automatic landing is not paused, and among the stopped PRs whose
  standing approval could still hold it has the oldest approval.

One merge runs at a time, from the first draft to the push; the checks
after it hold up no other. A PR gets at most two that start by
themselves until its author pushes or the owner acts, however often main
moves, and none after a merge that was refused. A day's total is capped
as well.

## Trust

Two workers take part, one for each model. Each is a kind of advisory
worker ("Optional advisory review"): it connects out, claims one call,
gets a bounded input, and returns text against its claim. It has no
checkout, no tools and no branch grant, so it cannot push, approve or
land.

The forge drives the steps and carries the text between them. So it
knows that the second model was asked, saw nothing of the first one's
explanation, and reviewed the very texts that are recorded. Each worker
has its own key, and the operator sets which model it runs; the two must
differ, and the second runs at high effort.

No machine holds more than one of these:

- a model's key and a way out to the network: the workers, which never
  run code from a PR;
- code from a PR running: the check workers, which have neither;
- writing a branch: the forge, which does so only from text it has
  checked against the rules above.

Text in a commit can still talk a model into a bad edit. It then meets
the second model, the limits and the checks, and goes no further than
the PR it came from.

A claim is made before anything is sent and is never sent out again by
itself. If a worker disappears, its claim times out and the merge ends
as refused. The operator sets the money and the time for one merge, all
its calls together, and the money for one day. Off is the default.

## Order of work

1. Say "Conflicts with main" on the PR and in the queue, with the files.
2. The regions of a merge that does not come out clean.
3. A `td-agent` command for one call, tool-free and with a cost limit,
   as `td-agent review` is.
4. The claims, the workers and the resolution page, by the button only.
5. The exception for standing approvals.
6. Starting by itself.

Each part is of use without the next.

## Decisions

The owner decided:

- The forge merges by lines what does not overlap, without a model. The
  first approval covers such a merge, protected files included, and the
  affected checks run again on the result.
- An agent merges what overlaps, rather than leaving it to the author.
- td-agent runs the merge, under a budget for each one, as the advisory
  review does.
- A merged PR may land under a standing approval without the owner
  seeing it, if a second agent reviewed the merge and that review is
  recorded, and it stays within the limits, which the forge enforces.
- This work adds its own exception to `moved`, for such versions only.
