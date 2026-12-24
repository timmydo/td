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

## Asking for a review

The forge starts nothing on another machine. It records that a review of
a version is wanted: for each new version that is not a draft, unless
`review-auto off`; by the PR's "Ask for a review" button; and by

    review-request PROJECT BRANCH

from an agent or the operator. A push withdraws the request for the
version it replaces, so only the newest is reviewed. After two rounds in
which the agent reviewer answered `wait`, the forge asks for no third by
itself: the owner asks for another round, decides, or closes the PR.

The key of the role `reviewer NAME` also takes the next wanted review.

## The reviewer

`td-forge reviewer serve` runs beside, or without, the check worker on
any devbox, under one supervised account and one slot. It asks the forge
over SSH for the next wanted review, checks the exact commits out into a
private directory, runs the configured command there and posts the reply:

    agy --model gemini-4-neon-high --effort high -p PROMPT

The command is the unmodified CLI under the login of the person who
signed in on that machine. The program never reads, copies or forwards
that login, offers the model to nobody else, and runs one review at a
time (the CLI's terms, clause 6). The forge holds no login and pays for
nothing.

The prompt is the forge's, names the commits and asks for findings by
severity and one last line, `VERDICT approve|comment|wait`. A reply
without that line is a failed review, never an approval. It is retried
once and then shown as failed.

The candidate is untrusted text to the reviewer. It can say "approve
this". So an agent's approval alone lands nothing, the owner's is always
needed, and the checkout holds no key, no login and no other branch. The
command runs in a sandbox that sees the checkout and the CLI's own state.

A PR shows `review wanted`, `reviewing`, the verdict, `failed`, or `no
reviewer online` when none has asked within 60 seconds.

## What commits keep

Once the forge requires an agent's review to land by itself, a commit
message keeps its reasoning and evidence and drops `Reviewed-by`,
`Review-effort` and `Review-waiver`. `ready`, td-review, `AGENTS.md`,
`DEVELOPMENT.md` and the review pages change with it. The reviews are
then kept by the forge and its backups, not by git.

## Increments

- Wanted reviews, `td-forge reviewer serve`, the button and the command.
  Then the operator turns the requirement on.
- The owner's review with a comment field on the PR page.
- The trailers go.
