# Issues on the forge

A proposal for a list of open work in td-forge. Nothing here is built.
It depends on automatic landing, which is not on main yet. Where this
file and the design of a crate it names disagree, the design holds. Its
content moves into `td-forge/DESIGN.md`, `td-forge/OPERATOR.md`,
`td-https/DESIGN.md` and `DEVELOPMENT.md` as each part lands, and this
file goes with the last one.

## What an issue is for

An issue says that something is left to do. It is not a record of why
the project is the way it is.

- Decisions, rationale, evidence and constraints live in git: in the
  commit that acts on them, or in the document that owns the subject.
- Losing every issue would cost the list of open work and nothing else.
  Nothing in the repository may need an issue to be understood.
- An issue has no comment thread. New information replaces the
  description, or it is a decision and is committed.

The owner decided that durable information lives in git, that agents may
file and close issues, and that only the owner sets priority, and has
approved the design below.

## An issue

- A number, never reused, written `#1001`. It is the one identifier a
  person sees. Counting starts at 1001: messages in main's history name
  issues of the project's former host up to #934, and `#12` would mean
  two things.
- A title of one line, up to 120 bytes.
- A description of plain text, up to 4 KiB, shown as written. It is
  edited in place and may be empty.
- An area, one word such as `forge` or `td-web`, to filter by.
- A priority: now, next, later, or not sorted. A new issue is not
  sorted, whoever files it.
- Open or closed. A closed issue names the landed commit that closed it
  or a reason of one line, up to 256 bytes. It can be reopened.
- Who filed it, who last changed it, and when.

An edit names the version it read and is refused if the issue has
changed since, so two writers cannot overwrite each other unseen. Old
text is not kept; the page shows who changed the issue last.

The owner keeps the list of areas, up to 64 words of lowercase letters,
digits and hyphens, 32 bytes at most. `other` is always one of them. A
name not on the list is refused with the list, so a typing error makes
no area. Removing an area stops new uses of it; issues that have it keep
the word.

There are no assignees, milestones, due dates, attachments, votes or
notifications.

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
covers one column, knows no order and is exact about case, and the
bounds below make reading every row cheap enough.

The pages follow the site's rules: server-rendered, no script, native
POST forms, the same session, and `303` to the page showing the result,
which lands before this work. Every form works on a phone. The older
`review-cgi` route does not get them.

### Longer forms

The session gateway in `td-https` accepts only the root path and refuses
a POST body over 1,024 bytes, before the forge sees it. A description
needs more. The session profile gets one more path, `/issue`, which
takes only POST, with a body of up to 32 KiB: a browser sends each line
end as six bytes and other characters as up to three for each byte, so
4 KiB can become 24. Everything about `/` stays as it is.

A body to `/issue` can come from anyone who reaches the site. The
gateway holds at most those 32 KiB for one, within its present limits on
connections. The forge checks the session from the cookie in the header
fields before it interprets the body. Without a session it reads the
body to its end, discards it and refuses; closing early would reach the
browser as a gateway error.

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

## Storage

Issues are rows in the forge's td-db store, so the existing logical
backup carries them. They need one schema version, after the one
automatic landing adds.

At most 1,024 issues are open; filing or reopening one more is refused.
At most 4,096 closed ones are kept, and then the one closed longest ago
is deleted. Nothing is lost by that which git should have had.

An issue costs no query on any page that does not show issues, with two
exceptions the request-cost counters pin: the queue page's one count,
and one lookup on a PR's page.

Issues are private like the rest of the site. No mirror, export to a Git
host, check report or advisory request carries them.

## Order of work

This starts from the branch that adds automatic landing, which changes
the same schema, landing code and pages.

1. The longer forms in `td-https`.
2. Storage, the operator's commands and the pages.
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
