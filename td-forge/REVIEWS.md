# Reviews on the forge

A design for what is left to build. What the forge does today is in
`DESIGN.md`, "Agents' reviews" and "Standing approval". Each increment
moves what it builds into `DESIGN.md` and `OPERATOR.md`; the last one
deletes this document.

A pull request is reviewed on the forge, by the owner and by an agent.
Both give a verdict there, the author reads it there, and the forge lands
the branch once its checks and both reviewers allow it.

## The owner's review

The owner gives the same verdicts as an agent: `approve`, `comment` and
`wait`, with a text of up to 64 KiB, required for the last two, and the
line comments of "Review feedback". `reviews` prints them for the author
with the agents'.

The owner's `approve` and `comment` are for this version, or standing.
The owner chooses on the form. An approval lands by itself, unless the
form's "Land by itself" is unticked, and the owner can end it at any
time. This replaces "Land when ready". The owner's `wait` holds as an
agent's does.

## What commits keep

Once the forge requires an agent's review to land by itself, a commit
message keeps its reasoning and evidence and drops `Reviewed-by`,
`Review-effort` and `Review-waiver`. `ready`, td-review, `AGENTS.md`,
`DEVELOPMENT.md` and the review pages change with it. The reviews are
then kept by the forge and its backups, not by git.

## Increments

- The operator sets a [reviewer](DESIGN.md#the-reviewer) up, has the forge
  [ask for reviews](DESIGN.md#asking-for-a-review) by itself, and then
  requires one.
- The owner's review with a comment field on the PR page.
- The trailers go.
