# td-review

td-review reviews and lands the branches pushed to a plain Git remote,
from a clone of its own, as one integrator. td's own repository does not
land this way: its agents push to the td forge, where the owner lands
each pull request in the browser (`DEVELOPMENT.md`, "Push" and
"Landing"). td-review remains for a repository whose remote is ordinary
Git, such as a td-vm host origin (`td-vm/DESIGN.md`).

`ready` reads review records with td-review's parser (`src/reviewer.rs`,
which the repository's `builder/src/ready.rs` includes), so both apply
one policy; the repository's `tests/review-record.cases` pins it for
both.

# Use

td-review opens a td-ui window on the session's Wayland compositor:
`/bin/td-review` in a td image, or `~/.local/bin/td-review` on a host after `./install-apps`
(rerun it after a pull to replace an older copy). Its git has no terminal
to ask on. On a host with td-pinentry beside it, as `./install-apps`
places it, and a `WAYLAND_DISPLAY`, ssh's passphrase and git's password
prompts open td-pinentry's window, unless the environment already names
an askpass program or git's `core.askPass` answers git's; a gpg
passphrase does once `~/.gnupg/gpg-agent.conf` names it as
`pinentry-program` (td-pinentry/DESIGN.md). It lists remote
branches and their review records, `r` replays the branch's commits onto main,
`p` pushes, and `w` sweeps fully landed worktrees. Rebase landing preserves
each commit, subject, body, and review record. The post-push branch and worktree
sweeps remove fully landed ordinary branches and skip `-rolling` workstreams.
In a review, press `f` or click the title to list changed files. Click a
row or use the arrows and Return to read that file's patch. Use `[` and
`]` to move between files, Escape to reopen the list and `a` for **All
files**. The list and individual patches come from the original preview.
Only All files offers `r` and `s`. Both land the whole branch.

Press `C` to preview remote branches whose fetched tip's committer date is
more than seven days old. The plan covers all rows across pushable remotes,
including unmerged branches and `-rolling` workstreams. It keeps the
selected base, main, master and remote defaults. A stale tracking row is
marked skipped if a push endpoint no longer advertises its fetched tip.
Return to the branch list and press `F` to fetch and prune stale rows.
Confirm the preview with `y` to
delete the listed tips. From the command line, `td-review --cleanup` shows
the plan and `td-review --cleanup --yes` applies it. A lease protects each
remote copy if someone pushes to it after the last fetch. If a remote
cannot be checked, cleanup reports it, processes the other remotes, and
returns a failure status on the command line.

Started with `--choose-repo` instead of in a work tree, it first opens a
chooser: the repositories its window opened before, most recent first
(saved in `~/.config/td-review/repositories`, which no application view
can write), then a folder browser from `~/src`, where Return only
enters a folder and Ctrl+Return opens the one in view. The folder
chosen must be a work tree's top through its own `.git`, so a
repository in a folder above is never taken for it, and no `GIT_DIR`
or like variable may override it. Git then runs in it as it would
under `-C`, repository configuration included.
