# Releases the forge publishes by itself

A design, not yet built. Today a person runs `./publish` on a machine
that holds the release key ([OPERATIONS.md](OPERATIONS.md)). This says how
main could be published without one, and what the owner has to choose
first.

## Decisions for the owner

1. **Which key signs unattended releases?** Recommended: a new one, under
   a new root and in a bucket of its own, that only machines you opt in
   follow. The key you have now keeps signing by hand what every other
   machine follows. The alternative, giving today's key to an unattended
   machine, lets whoever breaks into that machine ship an image to every
   installed desktop and server, with no expiry to end it.

   **Should the new root expire?** Recommended: yes, yearly. A stolen key
   then stops working by itself. The price is a run every day even when
   main has not moved, because such a root's heads last 24 hours, and a
   new root each year; if publishing stops, those machines cannot update
   until it resumes, but keep running.
2. **Which machine builds and signs?** Recommended: one machine at your
   home with KVM, not the forge VM and not one where agents work. Name
   it, or say that you want a cloud one, which costs money.
3. **How often?** Recommended: a new image at most once a day, and only
   when main has moved.
4. **Which profiles?** Recommended: `server-x86-64` first, then
   `forge-server-x86-64`, then `system-x86-64` without its ISO.
5. **How does a machine come to follow this publisher, and may an
   installed one change?** Nothing on a running machine can do it today.
   Recommended: compose it into a new server's disk, and leave installed
   machines and all desktops as they are. The real forge would then
   follow it only after a rebuild, or a new command that you approve.
6. **What must pass before a release?** Recommended: the whole check and
   the integration tier, both run by the release machine on the exact
   commit. No release goes out while either is red. The cheaper choice,
   trusting the forge's checks, needs rules for each way past them.
7. **May commits that reached main past the forge's checks be released?**
   That is a landing you overrode, or `set-main forward`. Recommended:
   yes, if decision 6 stands, since the release machine then runs what
   they skipped. The report names them.
8. **Should any machine install these releases without being asked?**
   Recommended: no, not as part of this. Today a machine updates only
   when its administrator says so, and that stays the last safeguard.

## What a release key can do

A root document names one release key. That key signs every profile's
releases under that root, so a key cannot be limited to servers. The
official root has no expiry: a stolen key works until each machine
learns a new root, and an attacker who controls what a machine downloads
can keep the new root from it ([RELEASES.md](RELEASES.md), "Trust and
availability"). The upload credential alone cannot forge a release, but
it can delete or withhold them.

So the unattended key gets its own root, made and kept offline like the
present one, and its own bucket, address and upload credential. The
release protocol does not change. A theft then reaches the machines that
opted in and no others. It also ends a hazard: `./publish` and an
unattended publisher would otherwise write one bucket, and only one
publisher at a time may do that.

Opting in is the part that is missing. `td-admin configure-release` sets
an address and root only where there is none yet, and td-admin gives
desktops and plain servers the official ones when it first starts. A
forge image starts without any, but the command needs root and refuses
SSH, and a running server has no console login to run it from.
`trust-publisher` replaces a desktop's root but keeps the address.

The unattended bucket carries no source mirror; the official one stays
the mirror.

## Where it runs

| Place | Verdict |
|---|---|
| Forge VM | No. It has 2 vCPUs, 8 GB and a 100 GiB disk shared with the database, and it faces the internet. |
| A check guest | No. It runs code from branches nobody has approved. |
| A developer's account | No. Any branch's tests can write `~/.td`, and a build reuses outputs from there. |
| Dedicated accounts on a trusted machine | Yes. |

That machine uses two accounts:

- **The build account** fetches main from the forge, checks and builds
  it, and keeps its own `~/.td`, which only main's commits have ever
  written. It has `/dev/kvm` for the integration tier, and no key and no
  upload credential.
- **The signing account** holds the release key and the upload
  credential and runs no code from the checkout. It takes a commit ID and
  a deployment, copies the deployment where the build account cannot
  write, and checks the copy: its manifest, that the image says it was
  built clean from that commit, and, asking the forge itself, that the
  commit is on main. Then it signs and uploads.

A td machine has no command for adding such accounts, and a plain server
image gives only root `/dev/kvm`. So the first release machine is a Linux host
with two ordinary accounts, or a td desktop after that is designed. On a
td host the signer can use the installed `/bin/td-release`; elsewhere it
needs a td-net the owner installed. Either way a new profile or metadata
format needs that program updated first.

This keeps a build step from reading the key. It does not make a
dishonest build honest: an image can claim a commit it was not built
from. Whoever can land on main, or control the build account, can still
ship an image to this stream. Building twice on separate machines and
comparing would narrow that; it is left out until such builds are shown
to be identical.

A key in a file can be copied by root on that machine. A hardware token
that signs without a touch would stop copying but not misuse, so it is a
later improvement and no reason to wait.

## Which commit is published

Once a day, if main has moved, the publisher takes its head, fetched over
SSH with the forge's pinned host key. It must descend from the commit
published last: main rewritten by hand stops publishing until a person
names the new starting commit.

The build account then runs the whole check and the integration tier on
that commit, on the machine itself. `td-builder main-integration` alone
is not enough, because it runs the recipe checks and the integration
tier but none of the unit tests. If either fails, nothing is published,
and the next daily run tries the head of that day.

Checking the commit itself makes the answer the same however it reached
main. The forge's log is still read, to name in the report every
override and `set-main` since the last release: looking only at the
newest landing would miss one before it. The log is private operator
history and only the operator can read it, so the publisher needs a
command of its own that returns just the resulting commit, the kind of
entry, and whether its checks passed or were overridden.

A burst of landings gives one release. Commits between two releases are
never published by themselves.

## What a run does

1. Ask the forge whether publishing is held. No answer counts as held.
2. Choose the commit, check it, and build each profile. With a warm cache
   on 8 CPUs a server image took two to three and a half minutes after
   about one for the tools; the checks before it take far longer.
3. Compose a disk from each server release, as `./publish --server`
   does.
4. Ask about the hold again. Pull the bucket's history, sign, upload the
   objects, and replace the signed head last. A machine sees the old
   release until that moment, so a run that dies earlier publishes
   nothing.
5. Fetch the release back from its public address as a client would, and
   verify it.
6. Collect old releases. Under a root that expires the present rules do
   this. Under one that does not, each upload holds everything in the
   repository for another seven days, so with more than one release a
   week nothing is ever collected, and the hold would have to be kept for
   each replaced release instead.

If the root expires, a day without a new image still signs a fresh head
for the current one, and once a month its index, held or not: a hold
stops new images, and must not stop machines from installing the one
they were offered.

A signed release cannot be taken back, because clients refuse to go to a
lower one. A bad one is fixed by reverting on main and publishing again,
so the owner needs a "publish now" that skips the daily wait and nothing
else, and a "hold" that stops publishing until it is lifted. The forge
keeps both, and only its operator can set them.

## What the forge shows

The publisher reports over an SSH role that can only add to this record.
The forge keeps the last report per profile and shows on its main page:

| State | Meaning |
|---|---|
| published | the commit, when, the release's digest, and how many landings main is ahead |
| building | the commit and since when |
| failed | the step and the last lines of its log; a red check is one |
| waiting | main was rewritten and needs a starting commit |
| held | who held it and why |
| silent | no report for two days, whatever the last one said |

"Silent" is worked out by the forge itself, since a publisher that is
switched off cannot report. `td-infra monitor` treats failed, waiting and
silent as alerts.

A failed release never blocks a landing, and the previous release stays
available.

A release nobody expected would show by comparing the public signed head
with the last report: its version and the digest of the release it
names, not the commit, which a forger can copy. That finds a stolen key
used elsewhere. It does not find an attacker on the release machine, who
can also send the report. The operator's own machine should do the
comparison, in `td-infra monitor`: the forge has no HTTPS client, and
giving it one for this is not worth it. `td-release` needs a command that
verifies a head without downloading the image.

## Order of work

Each step is useful by itself.

1. A command that checks, builds, signs and uploads one named commit from
   the two accounts, run by hand against a test bucket and a test root.
2. A server disk composed with a publisher of the caller's choice.
3. Choosing the commit, with a dry run that prints the choice and each
   refusal.
4. On the forge: the publisher's view of the log, the hold, the report
   role and the page. In `td-infra monitor`: the alerts and the
   comparison.
5. The daily run for `server-x86-64`, followed by one test server.
6. The other profiles.

Steps 1 to 4 need none of the real keys. Step 5 waits for the owner to
make the root, the release key and the bucket.
