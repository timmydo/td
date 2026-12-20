#!/bin/sh
# revert-suspect.sh — form the revert of the commit that broke main.
#
# The optimistic-merge heal primitive (DESIGN §7.2). Main is NON-strict, so two
# independently-green branches can land into a red main (green(A)+green(B) !=
# green(A∪B)). Healing is an AGENT DUTY, not an automated workflow: when an
# agent sees a gate red on main, it runs this to revert the suspect onto a
# heal/revert-<sha> branch, pushed to origin and landed as usual.
#
# A landing REPLAYS a branch's commits (AGENTS.md "Parallel work"), so it can put
# several on main and HEAD is not automatically the suspect: name it with --ref
# once `git log` says which increment broke the gate. The default stays HEAD
# because the last commit is the common case, not because a landing is one
# commit. This forms the revert branch locally; pushing it is the pull request.
#
#   ci/revert-suspect.sh                 # revert HEAD on a new heal/revert-<sha> branch
#   ci/revert-suspect.sh --ref <sha>     # revert a specific commit
#
# The revert branch is based on the CURRENT HEAD (main) and reverts the suspect,
# so it stays a minimal revert even if main advanced past the suspect.
#
# Loop guard: refuses to revert a commit that is ITSELF a revert (subject starts
# "Revert ") and exits 3 — a revert that itself reds main is a human's problem,
# not something to revert-storm.
set -eu

ref=HEAD
while [ $# -gt 0 ]; do
  case "$1" in
    --ref) ref=$2; shift 2 ;;
    -h|--help) sed -n '2,16p' "$0"; exit 0 ;;
    *) echo "unknown arg: $1" >&2; exit 2 ;;
  esac
done

sha=$(git rev-parse --verify "$ref^{commit}")
short=$(git rev-parse --short "$sha")
subject=$(git log -1 --format=%s "$sha")

# Loop guard: never revert a revert.
case "$subject" in
  "Revert "*|"revert "*)
    echo "refusing: $short is itself a revert ('$subject') — heal loop guard; a human should look" >&2
    exit 3 ;;
esac

# Replayed commits are single-parent (git revert needs no -m); guard a stray
# true merge commit anyway.
parents=$(git rev-list --parents -n1 "$sha")
# rev-list emits only space-separated object IDs.
set -- $parents
if [ "$#" -gt 2 ]; then set -- -m 1; else set --; fi

branch="heal/revert-$short"
git switch -c "$branch"
git revert --no-edit "$@" "$sha"
echo "prepared revert of $short (\"$subject\") on branch $branch"
echo "land it: git push -u origin HEAD:refs/heads/$branch opens its pull request (DEVELOPMENT.md, Push)."
