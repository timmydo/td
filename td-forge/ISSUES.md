# Issues on the forge

A proposal for a list of open work in td-forge. All but closing an issue
from a commit is built. Where this file and the design of a
crate it names disagree, the design holds. Its content moves into
`td-forge/DESIGN.md`, `td-forge/OPERATOR.md`, `td-https/DESIGN.md` and
`DEVELOPMENT.md` as each part lands, and this file goes with the last
one.

What an issue is, its pages, how the store holds it and the commands of
the operator and of agents are in `td-forge/DESIGN.md`, "Issues". The
owner has approved the rest below.

## Closing from a commit

A commit names the issues it finishes in a paragraph of its own, right
above its review trailers, or above the `Next:` block if it has one.
The paragraph holds nothing but lines of this form:

```text
Fixes #1001
```

The form is exact, so that a message quoting or reverting such a commit
closes nothing. The message must make sense without the issue.

When the forge prepares a PR it reads these lines from the commits
selected for landing and stores the numbers with the prepared candidate,
each with the commit that will be on main. A candidate holds up to 32
different ones; the PR page says so if there are more, and the rest are
ignored. They are plain numbers: one that names no issue does nothing.

The PR page shows the issues its candidate names, and an issue shows the
open PRs whose current candidate names it. A push, a landing or a
deleted branch replaces or ends the candidate, so no link outlives it.

Closing is separate from landing. The forge already logs each landing
with its candidate. A pass follows that log from its own place in it,
closes the open issues that candidate names and advances its place in
the same transaction, one landing at a time. `prepare-live` runs it, and
an operator's command does where that does not run. It starts at the
log's end when the feature is installed.

So a landing never waits on or fails because of an issue, and a pass
that was cut short is repeated by the next one and changes nothing
twice. `set-main` has no candidate and closes nothing.

## Cost

An issue costs no query on any page that does not show issues, with two
exceptions the request-cost counters pin: the queue page's one count,
and one lookup on a PR's page.

## Order of work

1. The longer forms in `td-https` (built).
2. Storage, the operator's commands and the pages (built).
3. The agents' SSH commands, with a line in `DEVELOPMENT.md` sending
   leftover work to an issue instead of a private note (built).
4. `Fixes #1001`: the numbers stored with a candidate, the pass after a
   landing, and the links on both pages.
5. Filing the starting list, once the owner has been through it.

## Open

- **Handoffs.** `DEVELOPMENT.md` ("Parking") puts a stopped increment's
  resume point in a `Next:` block of its last commit. That stays: it is
  about that branch. Work that outlives the branch becomes an issue.
- **Design documents' plans.** Several documents carry a roadmap or a
  "to come" list. Those saying what order to build in and why are design
  and stay. Bare to-do lines move to issues, and leave the document in
  the change that files them. Nothing in the repository may need an
  issue to be understood.
