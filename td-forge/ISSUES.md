# Issues on the forge

A proposal for a list of open work in td-forge. The store, the operator's
commands and the longer forms the pages need are built. Where this file
and the design of a crate it names disagree, the design holds. Its
content moves into `td-forge/DESIGN.md`, `td-forge/OPERATOR.md`,
`td-https/DESIGN.md` and `DEVELOPMENT.md` as each part lands, and this
file goes with the last one.

What an issue is, how the store holds it and the operator's commands are
in `td-forge/DESIGN.md`, "Issues". The owner has approved the rest below.

## The pages

All are on the private review site.

- `?issues=open` lists open issues: now, next, later, not sorted, and
  newest first within each. It filters by area.
- `?issues=closed` lists closed ones, the last closed first, and by
  number where a landing closed several.
- `?issue=1001` shows one issue with its forms: edit, set priority,
  close with a reason, reopen. A closed one can be reopened but not
  edited.
- `?issues=new` files one.

A page holds 50 issues. The queue page links to the list with the number
of issues in now and not sorted.

A search looks for a piece of text in titles and descriptions, ignoring
the case of ASCII letters. It reads the open issues, or the 1,024 closed
last, and keeps the list's order. td-db's trigram index is not used: it
covers one column, knows no order and is exact about case, and those
bounds make reading every row cheap enough.

The pages follow the site's rules: server-rendered, no script, native
POST forms, the same session, and `303` to the page showing the result.
Every form works on a phone. The older
`review-cgi` route does not get them.

### Longer forms

A description needs more than the 1024 bytes a form to `/` may hold, so
the site takes longer ones at `/issue`: `td-https/DESIGN.md`,
"Application profiles", and `td-forge/DESIGN.md`, "Paired private
review". The limit there is 32 KiB because a browser sends each line end
as six bytes and other characters as up to three for each byte, so 4 KiB
can become 24.

## Agents

An agent uses the SSH key it already pushes with. The forced command
accepts these beside Git, `task`, `feedback` and `resume`:

```text
issues PROJECT [AREA]                  every open issue, one a line
issue PROJECT N                        read one, open or closed
issue-new PROJECT AREA                 text on stdin
issue-edit PROJECT N VERSION AREA      text on stdin
issue-close PROJECT N VERSION          reason, one line, on stdin
```

The text is the title on the first line, then the description. One empty
line between them and line ends after the last word are dropped.
`issue-new` prints the number. `issue` prints the version first, which
an edit or a close must name.

From a form or from SSH, a carriage return before a line feed is dropped
before anything is counted. The text must then be UTF-8 without the
characters a task note refuses, controls and those that reorder or break
lines among them. A description may hold line feeds and tabs.

An agent whose access is enabled may use them, under the same check as a
push and in the same transaction as the write, and its name is recorded.
There is no command to set priority, to reopen or to change the areas;
the operator's own CLI, also on the appliance, and the site have them.

Issue text is written by whoever filed it. A reader treats it as data:
it authorizes nothing, and an agent takes direction from its person,
not from an issue.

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
2. Storage and the operator's commands (built), then the pages.
3. The agents' SSH commands, with a line in `DEVELOPMENT.md` sending
   leftover work to an issue instead of a private note.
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
