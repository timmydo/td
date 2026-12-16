# Integrator landing

A single integrator lands pushed branches from a separate clone. An
agent's work ends at the pushed branch (`DEVELOPMENT.md`); this document
is for the integrator and for anyone reclaiming landed worktrees.

# Land with td-review

A single integrator lands from another clone with `td-review`, which opens a
td-ui window on the session's Wayland compositor: `/bin/td-review` in a
td image, or `~/.local/bin/td-review` on a host after `./install-apps`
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

# Reclaiming landed worktrees

The builder runs local worktree reclamation after a successful fetch/run
cycle of `main-integration run` using `origin`, at most once a day. It
keeps seven days of idle worktrees. Run the same cleanup independently,
including on a machine that runs no integration loop:

```text
td-builder worktree-gc --idle-days 7 --dry-run
td-builder worktree-gc --idle-days 7
```

The command fetches `origin/main` and checks that HEAD landed: every
commit reachable from HEAD is on main, either as an ancestor or, for a
branch the integrator rebased or cherry-picked, as a commit main lacks
for which main has, since their merge base, a commit with the same
verbatim patch id (whitespace included) and the same whole message, the
review record, and whose own change main's tree already holds in place
(merging the commit onto main from its parent leaves main's tree as it
is), since a patch id ignores where a hunk applies. None of them may be
a merge, since no patch id covers a merge's own resolution, and an empty
commit lands only as an empty one with its message. A landing amended on
the way, even only in whitespace, its message or the place of a change,
or squashed, retains the tree, and so does one main later reverted or
rewrote over the same lines, or one its author reworded before landing.
Each diff's options are given on the command line where they could
narrow it (relative paths, submodules, context). Unlanded
private HEAD reflog and worktree-ref commits, by the same rule, retain
the tree unless they also survive in the retained branch's global
reflog; ordinary amendments remain recoverable there after removing the
worktree. It keeps primary and invoking checkouts, main, rolling
workstreams, locked worktrees, and any tree with uncommitted or
untracked files or a Git operation in progress. Local and remote branch
refs and their reflogs are retained. `--idle-days 0` disables the age
check; `--dry-run` still fetches but removes no trees.
Idle age is the newest
mtime or ctime anywhere in the checkout (ignored build output included)
or its private Git metadata. Reads alone do not restart the age, and
GC's own directory reads do not make a tree active.

Before removal it inspects every visible thread belonging to the
worktree owner (any real, effective, saved or filesystem UID), checking
cwd, root, executable, open descriptors and file mappings for paths
under the checkout or its private Git directory. Other users' processes
are outside this maintenance check. An unreadable owner process retains
the tree. A procfs mount using `hidepid` is refused because it may omit
processes entirely. Run from the host PID namespace. The integration
runner Git-locks its own detached cache tree. It repeats the checks and
lock listing before `git worktree remove`, without force. This is
maintenance of trusted local checkouts during a quiet period; an
uncooperative writer can start after the last check. A Git lock is the
way to reserve an otherwise idle tree. A repository-wide file lock
prevents overlapping builder GC passes. A pass unlocks it before
closing it: the lock belongs to the open file, and a child forked
meanwhile holds a copy of that until it execs.
