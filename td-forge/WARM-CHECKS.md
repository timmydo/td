# Warm and durable forge checks

Status: the first increment, forge-mode ready and the manifest, is
built; `CHECKS.md` ("Forge mode") and `td-forge/DESIGN.md` ("Optional
ready runner", "Shared ready reports") state it. Everything after it is
a proposal. Until an increment below lands and amends the documents it
names, `td-forge/DESIGN.md`, `CHECKS.md`, `BUILD-CACHE.md` and
`TRUST.md` stay normative, and where this document differs from them,
they win.

This document proposes two things for td's forge builder checks. First,
how a check starts warm without letting one PR's code poison another's
verdict. Second, how a check's verdict keeps counting when main moves,
so a pending PR is not sent back to a cold check that takes hours. The
owner's requirement is both together: "yes we need faster/warm build
checks, but they also need to not expire when main moves".

## Where check time goes

A forge check runs the trusted builder's `ready --base AGAINST` in a
disposable KVM guest (`td-forge/DESIGN.md`, "Disposable td guests").
The guest has no build cache, no Cargo target directory, no check tool
slot and no verdict journal. Measured full checks on t14s took 4,829 s,
5,515 s and 8,780 s, which is 1.3 to 2.4 hours. Giving the guest 16 vCPUs
instead of 8 did not help: 5,515 s against 4,829 s.

`ready` already selects only the checks a branch's paths reach, so a
cold guest is not slow because it runs more checks. It is slow because
every selected check builds its whole closure from nothing: the
evaluator and stage0, the recipe closures under the recipe checks (the
Debian build root, the Rust toolchain assembly, td-link and every Cargo
recipe a check builds), and each Cargo group's own targets. The same
`ready` on a developer host takes 7–17 minutes. About 17 minutes of that
is with warm build caches and Cargo targets but no journal to answer
from. About 7.6 minutes is with the preflight journal's engine-keyed
reuse as well (`CHECKS.md`, "Preflight verdict journal").

Verdicts expire in two ways:

- **New preparation.** Under the `split` policy, the full check's
  CONTEXT binds the revision and selection but not main, so it carries
  over to a new preparation after a clean replay. The result check is
  per ticket and reruns. It is only `ready --record-only`, which is why
  it is cheap, but it also means nothing checks how the PR's code
  combines with the new main. Under the `candidate` policy, every
  preparation needs a fresh full check.
- **Suite rotation.** CONTEXT binds the policy version and the suite
  digest. The suite covers every trusted input: builder, kit, toolchain,
  source snapshot, limits and sizing rule. So every refresh, including
  one that only adds source archives for a new pin on main, rotates the
  policy and expires every pending PR's full check.

## The provenance rule

Today the landing gate rests on one property: nothing the PR's author or
their tools control can change the verdict. The PR's own code does run
in the guest. That code is what the human reviews, so it adds no hidden
influence. Any warm state has to keep that property, which this design
states as a rule:

**Everything that executed to produce a verdict that gates a landing is
either reviewed main or the exact diff the landing's reviewer sees.**

Every reuse decision below follows from this rule:

- **Trusted writers only.** A cache or verdict that later checks read
  may be written only by a run that executed nothing but reviewed main.
- **A PR run exports one thing.** That thing is its report. The report
  is reused only for the same diff, meaning the same submission revision
  and the same selection.
- **Same-run sabotage is visible.** PR code running in the guest can
  sabotage its own run, for example a build script that overwrites
  another crate's test binary. The rule allows this because that code is
  in the diff under review, exactly as it is today. What the rule
  forbids is code the reviewer never sees reaching the verdict: an
  earlier push, a different prefix, or another PR.

## What a check may reuse

| Item | Who may write it | Key | Readers | Why a PR cannot poison it |
| --- | --- | --- | --- | --- |
| Guest root image | The worker, from the trusted kit | The whole suite, supply inputs included, with the builder hash and input tree identities, as today | Every guest, as a private reflink | It is built from trusted inputs only, and a guest gets a private writable copy |
| Fetched sources and vendored crates | A trusted main build, through worker setup or refresh | Each pin's SHA-256 and each lock checksum (content addressed) | Every guest, read-only | The key fully determines the content, and the builder checks it against the candidate's own pins and locks |
| Recipe ladder (build cache, seed db, seed store) | Warm jobs of main commits only | Derivation (input addressed), within a chain keyed by the builder | Every guest, as a private reflink | Input addressing does not prove content, so only main code ever writes it, PR writes are discarded, and the chain restarts from empty on any builder change |
| Work-skipping memos: build-run memo, shell proof cache, check tool slots | Warm jobs of main commits only | Their existing keys, within the same builder-keyed chain | Every guest, read-only | These can skip a build, so they are treated like verdicts |
| Cargo target directories (a later, optional increment) | Warm jobs of main commits only | Cargo fingerprints plus anchored checkout times | Every guest, as a private reflink | Same as the ladder |
| Preflight, gate and recipe-check verdicts | Warm jobs of main commits | The existing journal and memo keys | Every guest, read-only | Only main code ran in the run that wrote them, and the guest mounts them read-only |
| A PR's own per-check verdicts | The trusted adapter, from its own run's manifest | The existing keys, plus the report's CONTEXT and each entry's originating tree | Later checks of the same revision and selection only | They are reused only for the diff whose code produced them |

Nothing a PR guest writes is ever read by another job. The worker takes
two things from a PR guest: its report, inside the existing bounded and
verified reply area, and the per-check manifest carried in that report.

### Options considered

The brief asked for four options to be weighed and one chosen:

- **(a) Caches written only by checks of main's commits, read-only to
  PR checks.** Chosen, for every artifact: the ladder and the
  work-skipping memos, and later Cargo targets. Main commits are
  reviewed code, and a landed candidate *is* a main commit, so (a)
  needs no separate path for landed candidates. This is what makes
  guests warm. Estimate: with the ladder and tool slots alone, a full
  check drops from 1.3–2.4 h to 25–45 minutes, because the Cargo groups
  still compile cold. With Cargo targets too, it approaches the local
  17-minute cold-journal figure plus guest overhead, 20–30 minutes.
- **(b) Content-addressed outputs whose key fully determines the
  content.** Holds for fetched sources and vendored crates, which the
  forge already shares read-only. It does not hold for recipe outputs.
  Those are input addressed: a malicious builder could publish any bytes
  under an honest derivation. It does not hold for Cargo targets or
  verdicts either. So (b) adds nothing beyond today's source snapshot.
- **(c) A per-PR cache across that PR's own pushes.** Rejected. Push one
  can plant a pass, or a poisoned rlib, that push two reuses. Push one
  may never be seen by the reviewer, because a force-push replaces it.
  That breaks the provenance rule. A per-PR cache is also not needed for
  speed once (a) exists: within (a), a PR's second push starts from the
  same warm main as its first.
- **(d) Verdict-level reuse only, keyed by each check's exact inputs.**
  Chosen for verdicts, and layered over (a). The keys are the existing
  journal and memo keys. The writers are main warm jobs, plus the PR's
  own previous run for the same diff. Without (a), (d) buys little for a
  first check, because a selected check that must rerun still builds
  cold. Over (a), importing main's journal clears the commands a PR's
  paths select but its narrowing does not reach. That takes a full
  check toward the local 7.6-minute figure plus overhead: 15–30 minutes
  without Cargo targets, 10–15 with them. (d) is also what makes a
  verdict survive a main move.

The choice is (a) for artifacts plus (d) for verdicts. Both follow the
same write rule: only runs of reviewed main write anything reusable, and
a PR's own report is reused only for its own diff.

## Warm images of main

A **warm image** is a pair of sparse Btrfs image files holding the
reusable part of a check's home. The two halves differ in how a PR guest
may use them.

- **Artifact half.** A PR guest gets a private writable reflink of it.
  It holds:
  - the ladder's build cache, seed db and seed store, with no daemon
    state, scratch or memos;
  - `~/.td/crates`;
  - once the later increment lands, the Cargo target trees.
- **Verdict half.** PID 1 mounts it read-only, as root, outside every
  job namespace, so no process in the job can write to it. It holds:
  - the preflight verdict journal;
  - the gate verdict journal;
  - the recipe-check verdict memo;
  - the build-run memo;
  - the shell proof cache;
  - `~/.td/check-tools-v1`;
  - the image's manifest.

Only the named directories are assembled into the images. No other part
of the warm run's home, no logs and no test leftovers go in. Global state
a main run left behind therefore cannot satisfy a PR's test.

### Production

A **warm job** is a worker-local job. The forge never assigns one and
cannot name its commit. When a slot is idle, the worker refreshes its
trusted main mirror as daemon mode already may: the fixed main ref, with
no force. When the mirror's main head has no warm image under the
current key, the worker runs a warm job for that head. A burst of
landings costs one warm job, because the worker always takes the newest
head, as main-integration does.

A warm job boots a fresh guest from the trusted root image. Its input
disk carries main's own objects and no bundle. Two more disks are
private writable reflinks of both halves of the newest existing warm
image under the same key, or empty images. Before chaining, the worker
checks with its trusted Git that every retained image's commit under
KEY is an ancestor of the head it is about to warm. If any is not,
because main was rewritten, it discards every image under KEY and
starts from empty. This decision rests on ancestry, never on whether a
fetch failed, so a rewrite the worker never saw fetched, because it
happened while the worker was drained or offline, is still caught.
Inside the guest, the adapter
runs the trusted builder's warm verb on main's commit. That verb:

- runs `td-builder check`, unscoped and undeferred, with every
  workspace and roster command, then every preflight `ready` can select
  (`net-test` included), reusing only the verdicts the previous image
  holds;
- collects the ladder down to this run's roots;
- trims the journals;
- writes the image's own manifest: main's commit and tree, the builder
  hash, the key and the chain's start.

On a clean poweroff the worker syncs both image files, stamps them with
the key, inode, length and change time, as the guest root image already
is, and renames them into place. It runs nothing from inside the guest
and never mounts an image on the host.

Warm images form a chain, and every link was written only by main
code. The first image under a key is built from empty by a reviewed
main commit. Each later image starts from an earlier image and runs a
later reviewed main commit. By induction, no PR code has executed on any
image in the chain. A failing check on main is not exported as a pass.
A PR whose selection reaches that check runs it.

Reviewed is not the same as correct. Build sandboxes bind the ladder
writable, so a defective main commit can leave bad bytes under an honest
derivation, and those bytes outlive the commit's revert. Input
addressing cannot detect this. The chain therefore restarts from empty:
- on any change to the builder or to the suite's verdict inputs;
- when a retained image's commit is no longer an ancestor of main's
  head (a `set-main` rewrite), as above;
- on the operator's explicit reset, which an incident on main calls
  for;
- after seven days or 64 links, whichever comes first.

A restart costs one cold warm job of idle worker time, never a PR's
wait.

### Attachment

A PR guest uses the newest warm image whose commit is an ancestor of the
job's AGAINST. It gets a private writable reflink of the artifact half,
a separate file in the job's scratch that is deleted with the job, and
the verdict half read-only. Nothing is ever written back.

The trusted Git objects on the input disk already reach AGAINST, so
they also reach the warm commit. The guest can diff the warm tree
against the candidate.

A warm image newer than AGAINST is not used. A missing image costs
speed, never correctness:

- the ladder misses and climbs cold;
- the journals find no comparable tree;
- Cargo rebuilds.

### Key, location and bounds

Images live in `SCRATCH/warm/KEY/`. KEY is the SHA-256 of the suite's
verdict inputs (see "Suite inputs and verdict lifetime"), the trusted
builder's hash, the enrollment's guest memory and the warm definition's
version.

- **Memory in the key.** Guest memory is in KEY because the preflight
  host key holds the memory cap, so journals from a different size would
  never match.
- **Budget.** Enrollment gains a warm budget: a byte cap and whether
  warm jobs run at all. With warm jobs off, checks are cold, as today.
- **Retention.** The worker keeps the two newest images per key. Under a
  superseded key it keeps none.
- **Free space.** A warm job starts only when the scratch filesystem has
  the budget free beside every slot's guest disks.
- **Cleanup.** Removing an image never affects a running job, because a
  job holds an independent reflink.
- **Contents.** Inside the image, the warm verb's ladder collection keeps
  only what the last main run needed (`BUILD-CACHE.md`, "Reclaiming the
  shared build cache"). The image therefore holds one main's working
  set, not a history.

### Scheduling and slots

A warm job runs only in a slot that is idle and offered. When the slot
is assigned a PR job, the worker powers the warm guest off and discards
its partial image before booting the PR's guest. The previous warm image
stays usable. Warm jobs take memory like a check slot
(`td-forge/DEVBOXES.md`, "Builder enrollment and capacity"), never more
than the slot's share.

### Suite rotation

The operator must drain workers before changing trusted inputs, and
issue a new suite digest for any change
(`td-forge/OPERATOR.md`, "Run checks in disposable td guests"). That rule
stands. A rotation that changes the verdict inputs or the builder changes
KEY, and the worker starts a new chain from empty. An old builder's
image is never carried forward, for two reasons. Ladder outputs are
keyed by derivation, not by the builder that realized them, so a
builder fixed for a sandbox, NAR or link-map bug would still hit
outputs built before the fix. And tool slots are keyed by source digest
alone. The old key's images are removed once no job under it runs. A
rotation that changes only supply inputs, such as new source archives
or time limits, leaves KEY alone.

## Cargo freshness in a warm guest

Cargo target reuse is a later, optional increment. Until it lands, the
artifact half holds no Cargo targets, and each rerun Cargo group
compiles cold. When it lands, it works as follows.

Cargo decides freshness from file modification times. A fresh checkout
is newer than every reused artifact, so without help Cargo rebuilds
everything. The trusted builder therefore anchors times before any
Cargo command. It never uses the guest's wall clock, which can step
back.

- **Warm job.** Every tracked file and directory gets one fixed time,
  T0. Cargo then builds. The image's manifest records TA, the newest
  modification time of any file the targets hold.
- **PR guest.** A file whose blob and mode equal the warm tree's at the
  same path gets T0. So does a directory whose tree equals the warm
  tree's. Every other file and directory gets TA plus one second.

This rule is sound for three reasons:

- **Unchanged content is never rebuilt.** A file at T0 has the content
  the artifact was built from.
- **Every change is rebuilt.** A changed, added or deleted file is
  either newer than every artifact or missing from Cargo's dep-info,
  and Cargo rebuilds in both cases. A build script's
  `rerun-if-changed` on a directory reruns only when that directory's
  tree changed.
- **Nothing else moves.** Paths outside the checkout (the toolchain and
  `~/.td`) and the checkout path itself, `/job/repo`, are the same in
  every guest under one key.

The diff is computed by the trusted builder from Git trees, never from
the PR. The reused trees are every Cargo-tagged target the preflights
use:

- the root `target`;
- each top-level `td-*` crate's `target` and its native fixture build
  directories, without their `out`;
- `net/target`;
- `.td-build-cache/crypto-target`.

The image never holds `target/release/td-builder`. The adapter's link to
the trusted builder takes that path, as it does today. Neither the warm
job nor the PR guest uses incremental compilation. If anchoring fails,
the guest deletes the reused targets and builds cold. It never runs with
partial anchoring.

## Verdicts in the guest

In a forge guest the trusted builder runs `ready` in a forge mode, which
changes three things:

- **Reuse answers only from read-only sets.** Two sets count: the warm
  image's verdict half, mounted read-only, and the prior manifest below.
  This applies to every memo or slot that can skip work, not only to
  verdicts:
  - the preflight and gate journals;
  - the recipe-check memo, the build-run memo and the shell proof
    cache, which td-recipe-eval reads;
  - the check tool slots and the checkout's stage0 and evaluator
    placement memos;
  - the stage0 cold-compile slot.

  The run's own copies are still written where the run needs them, but
  they are never consulted for reuse. The cold-compile slot is not used
  at all, so `stage0-cold-start` always compiles its cold leg. Today a
  PR's build script or recipe step can write a pass, a memo or a tool
  into those writable places before the lookup that reads it. Closing
  that hole costs nothing in a guest, where nothing earlier in the run
  could legitimately have passed. Until the warm image lands there is
  no read-only set, so forge mode answers from none: every check it
  selects runs. When the import lands, td-recipe-eval reads its three
  memos from a separate read-only path, and its shell proof cache no
  longer empties or replaces itself in place there; until then the
  forge-mode shell proof cache lives in the run's own scratch.
- **Each run emits a per-check manifest.** For each selected check it
  records:
  - the check's name;
  - its journal or memo key;
  - how it was answered: ran and passed, ran and failed, reused, or
    deferred to main;
  - its wall time, and for a Cargo command the time Cargo reports
    compiling, and for a recipe check its phase times;
  - for each answer, its origin. A main origin names the main commit
    the check ran on. A candidate origin names that candidate's tree
    and its AGAINST. Either way it names the recorder digest, at
    execution, of the builder that judged the answer: the trusted
    builder, or for a gate or recipe check the checkout's stage0 one.

  The manifest also times each phase of the run (`CHECKS.md`, "Forge
  mode"), so guest time is measured rather than estimated.

  An origin is always the run that executed the check. A run that
  reuses an entry copies its origin unchanged, and a warm job copies
  the origin of a pass it reused from an earlier link. It also records
  the candidate's tree and the builder hash. The manifest emitter and
  importer, and the recipe-checks gate's parsing of td-recipe-eval's
  verdict, skip and deferral output, join `PREFLIGHT_RECORDER`. While
  nothing imports a manifest, every origin is the run itself, named
  once in the manifest's header, and only the emitter has joined.
- **The report carries the manifest.** `ready` writes the manifest to
  a descriptor that the adapter passes through `host-sandbox`, never to
  a file in `/job`. The adapter puts it in a bounded section of the
  report, at most 64 KiB. The verdict line gains its SHA-256. The
  report's evidence digest covers it, as it covers the rest of the
  report. The worker verifies the framing and the manifest digest
  independently.

The manifest is no stronger than `ready`'s exit status. PR code runs in
the same guest account and PID namespace as the builder and the
adapter, so it could trace either one and rewrite what they report.
Today the exit status rests on the provenance rule: sabotage that runs
in the check must be code in the diff the reviewer sees. The manifest
rests on the same rule. A forged entry in C1's manifest can carry only
into later checks of that same diff, where the same code would run
again. Running untrusted code under a separate guest account would
strengthen both; it is the follow-up "Decisions" names.

## Verdicts across main moves

Let C1 be the PR's candidate on main M1, and C2 the candidate after main
moves to M2 and the forge re-prepares it. If the selection and revision
are the same and the replay is clean, the diff D is the same and C2 =
M2 + D. In C2, each check the selection on C2 reaches is answered in
one of three ways:

- **Inputs unchanged from C1.** C1's passing run answers it, through the
  prior manifest. The inputs are the same, the PR's code is the same,
  and the provenance rule holds because D is still the diff under
  review.
- **Inputs unchanged from M2.** The warm image of M2 answers it. This is
  the case where D does not reach the check.
- **Inputs changed from both.** It runs. These are the checks that read
  both something D changed and something the move from M1 to M2
  changed, including a file both changed in different hunks.

"Inputs unchanged" means the existing reuse tests, nothing new:

- **Cargo commands.** The preflight journal's comparison: a pass on a
  comparable tree whose changed paths leave the command out of the
  Cargo selection, using the reader closure and the engine-keyed and
  binary-keyed rules of `CHECKS.md`.
- **Recipe checks.** An exact memo key match. That key covers the
  closure's recipes, embedded sources, locks, local-source trees and
  the engine and evaluator fingerprints.
- **Gates.** Gates keyed on the whole tree never carry across trees.

### Comparing with the run a verdict came from

Every carried answer is weighed against its origin, the run that
executed it, never against a report or warm link that only carried it.
The current builder does the weighing, so a builder whose narrowing has
since changed cannot pass its old answer along. This holds however many
times main moves and however many warm links reused the pass. Suppose
C0's run passed a command and C1's run carried it from C0. Then C2's
guest compares C2 with C0, not with C1. Likewise, a pass that warm link
M0 ran and link M1 reused is compared with M0, not with M1.

An origin carries only when all of these hold:
- **Its main is an ancestor of this job's AGAINST.** For a main origin
  that is its commit. For a candidate origin it is the candidate's
  AGAINST. The check is `merge-base --is-ancestor` in the guest's
  trusted Git, not mere presence: the worker's mirror keeps objects from
  history a `set-main` rewrite removed.
- **The origin's recorder digest equals the current builder's.** This
  covers the entries the trusted builder records. Gate and recipe-check
  entries are judged and recorded by the stage0 builder compiled from
  the origin's checkout, which the header's recorder digest does not
  describe, so none of them carries until the entry names its own
  recorder and that one is compared.
- **Its tree can be rebuilt.**
  - A main origin's tree is its commit's tree.
  - A candidate origin's tree is rebuilt: the trusted builder replays
    D's commits onto the origin's AGAINST with the guest's trusted Git.
    D's objects are in the new bundle. The result must equal the tree
    the manifest names.

  Recipe-check memo entries need no tree, because they match exact keys.

An origin that fails any test contributes nothing. That happens after a
`set-main` rewrite, a replay that differs, a missing object or a
builder that judges differently. A missing origin costs a rerun, never a
wrong pass. The forge keeps no old bundles and sends only the reports.
Comparisons name their origin directly, so the journal's window of
nearest trees does not apply. A report may name at most eight candidate
origins and eight main origins. Entries from further origins rerun.

### What must rerun

- **The intersection** of D's reach with the reach of the move from M1
  to M2.
- **Checks with no trusted verdict on file.** These include checks a
  new builder's selection adds.
- **Checks with no per-check key.** These rerun whenever they are
  selected:
  - `net-test`;
  - the allocation and lock policy checks;
  - `local-source-roster`;
  - the standalone format check;
  - `affected-self-test`;
  - the shell preflights.

  Several of them enforce invariants over the whole tree. Disjoint
  changes on each side, such as main editing `allocation-debt.tsv` while
  the PR adds an allocation elsewhere, can break them together.
- **The always-rerun set** below.

Three kinds of entry never carry: a failed verdict, a pass with a
skipped-gates marker (which was never journaled), and an entry deferred
to main.

### Deferral

`ready` defers to main the recipe checks that only engine or evaluator
changes re-key (`CHECKS.md`, "Deferral to main"). The deferral rule must
not hide the combination this design exists to test: D changed a
recipe, M2 changed the engine, and the pair never ran together.

So in forge mode deferral weighs only main's passes: those in the warm
image's verdict half. It never weighs the PR's prior reports. A check
defers only when its key on the candidate differs from main's pass
solely in the engine or evaluator component. That happens only when D
changed nothing else that the check reads.

In the example, the key on C2 differs from M2's pass in the recipe
component, so the check runs. The full check and every later check of
the PR apply the same rule. Whether a check defers therefore depends on
D alone, not on whether main moved while the PR waited.

With a warm image older than AGAINST, main's own recipe changes since
that image also show as non-engine differences. The check then runs,
which is conservative.

### Soundness edges

- **Semantic conflict outside both diffs.** For example, main changes
  the API of crate L, and the PR's crate P calls L. The move from M1 to
  M2 reaches L and every reader of L, P's legs included. D reaches P.
  P's legs are in the intersection and rerun. This rests on the reader
  graph that local `ready` already trusts. Where that graph cannot see
  an edge (a runtime path use, a computed include, an incomplete scan),
  it falls back to the whole crate. Unmapped paths prevent reuse.
- **Recipe graph changes.** Memo keys cover the whole closure. A recipe
  main changed beneath a check D also reaches changes that check's key,
  so neither C1's pass nor M2's matches it, and it runs.
- **Builder and suite changes.** Per-check keys already hold the
  builder components that judge a verdict:
  - engine fingerprint and recorder digest for engine-keyed commands;
  - loaded segments for binary-keyed commands;
  - engine and evaluator sources for recipe checks.

  The builder's selection and narrowing are not in those keys, so they
  never travel. The current builder recomputes the selection on C2 and
  makes every comparison against originating trees itself. Inputs that
  no per-check key holds (the guest kernel, runtime, monitor, worker and
  toolchain) are suite verdict inputs, and changing them expires every
  verdict (see below).
- **Test order and global state.** Verdicts are per Cargo command and
  per recipe check. A command's tests run in one process tree in a
  fresh guest, with only the named caches imported, so leftover state
  from main's run cannot reach them. Order across commands does not
  carry state, because the guest's test roots are fresh each run. A
  flaky test that once passed stays passed until its key changes, as it
  does locally. A fail never carries, and the forge's retry reruns from
  the imports, not from the failed run.
- **Prefixes.** A different selection is a different diff. The run that
  produced the prior pass executed commits the prefix's reviewer does
  not see, so a prefix gets no prior manifest. It still gets main's warm
  image.
- **Conflicts.** Preparation never resolves a conflict, so C2 is a clean
  replay or there is no C2.
- **Unmapped paths on main.** Today the preflight journal refuses any
  comparison whose changed paths include an unmapped one, AGENTS.md and
  most normative documents among them. After a landing that touches one
  of those, a pending PR's Cargo commands therefore all rerun. That
  fails closed, but it costs much of the benefit. The main verdict
  import increment adds a set of documents that a scan proves no test,
  build or check reads, which comparisons may then set aside. td-photo
  and td-pdf read their designs, so their designs stay mapped.

### The always-rerun set

Some checks always inspect what this run built, or have no per-check
key:
- `stage0-cold-start` and `recipe-rs`, when D's selection includes them;
- provisioning of stage0 and the evaluator;
- the review-record scan, the clean-tree check and the AGENTS.md
  budget;
- the sandbox gates keyed on the whole tree: the build-recipes prelude,
  `daemon-budget`, `sandbox-hardening` and the store gates;
- the unkeyed preflights listed above, when selected.

Locally the store and sandbox gates take seconds, and stage0 and
evaluator provisioning about 35 seconds each when built. In a warm guest
the provisioning is usually a tool-slot hit, because main built the
same sources. The `stage0-cold-start` cold leg always compiles. The
policy, roster and shell preflights take seconds. `net-test`, when
selected, takes minutes.

Estimate: 3–10 minutes for this set when D reaches the builder, recipes,
engine or `net`, and about a minute otherwise. Guest boot and staging
add 2–4 minutes. Every result check therefore costs at least 3–14
minutes. Removing the floor would mean re-keying those checks by their
inputs. This proposal does not do that.

### The result check

The record check becomes an **incremental result check**. It runs
`ready --base AGAINST` in forge mode on the exact candidate. Its imports
are the warm image and the latest passing report for the same CONTEXT.

It cannot be dropped, for three reasons:

- the forge runs no code and cannot compute a selection;
- the landing gate is an attested verdict on the exact tree that lands;
- the always-rerun set exists.

It replaces `--record-only`, which `ready` still performs as part of
every run. It also removes the semantic-conflict risk that "Rebasing
after ready" in `DEVELOPMENT.md` accepts for the forge's replay: the
intersection is tested before landing instead of on main after it.

On the first preparation the full check already ran on that ticket's
exact result, so it serves as the ticket's result check, and no second
guest boots. This replaces `split` with one policy, `incremental`:

- one check per ticket, on the exact result;
- the prior report carried by CONTEXT. CONTEXT binds revision,
  selection, store, epoch, the suite's verdict inputs and the verdict
  version (see below), but not main or the builder.

## Suite inputs and verdict lifetime

The suite digest splits in two:

- **Verdict inputs.** These are what a pass means and what no per-check
  key holds: the guest kernel, monitor and runtime kit, the worker and
  adapter (td-forge), the toolchain sysroot, and the check policy
  (deferral, forge mode). CONTEXT binds these.
- **Supply inputs.** These are what is available, not what a pass means:
  the source and vendor snapshot (content addressed and verified
  against the candidate's own pins and locks), warm budgets, time limits
  and the sizing rule, which is already not part of a check's meaning.
  The trusted builder also moves out of CONTEXT. A report names it, and
  every per-check key holds the builder components that judge a verdict.

The policy also keeps a monotonic **verdict version**, which CONTEXT
binds in place of today's policy version. A rotation increments it
whenever the verdict inputs change, even back to an earlier digest, so
"rotate the policy for changed inputs, even when restoring a previous
definition" still holds for what a pass means. The operator also
increments it when rotating to a builder that fixes how a verdict is
judged or recorded. The builder's recorder and manifest code is in
every journal key, but a fix elsewhere that made earlier passes
untrustworthy is a judgment only the operator can make. A supply-only
or ordinary builder rotation leaves the verdict version alone.

The operator's rotation rule is unchanged: drain, fence, new digest.
What each record pins changes:

- **Workers.** `serve-ready` and worker fencing pin the whole suite,
  verdict and supply digests both, so a stale worker never claims a
  job.
- **Tickets.** Preparations, claims, approval and landing pin the
  verdict-input digest and the verdict version, not the supply digest
  or the builder.

A rotation that touches only supply inputs, or changes the builder
without a verdict-version bump, therefore leaves every ticket current:
- a passing ticket stays passed and reruns nothing;
- a ticket still waiting for its check, or retried after a failure,
  runs under the new suite with its prior report, and reruns only what
  the new builder's keys or recorder digest no longer match.

That is sound only because the operator bumps the verdict version for
every builder change that fixes how a verdict is judged or recorded.
The increment that lands this states that duty in `td-forge/OPERATOR.md`.
A missing source can only fail a check, never pass it, so a supply
change cannot turn a carried pass false. A change to the verdict inputs
still expires every verdict. The next checks run warm, under the new
key's first image.

## Forge records and pages

The forge stores each report's manifest with the report, in
`external_objects`, bound to the job as today. `candidate-status` and the
queue gain no fields. The ticket's check state is still its latest
attempt. Like the verdict, the manifest is the trusted builder's
attestation from inside the guest. The worker verifies its framing and
digest, not its claims.

Pages name things as a person knows them (`td-forge/DESIGN.md`,
"Private review CGI"). Commit short IDs and builder names are allowed.
Revisions, preparation numbers, turns, generations and job digests are
not.

- **PR status.** While an incremental result check for a new main runs
  after a passing one, the status reads "Rechecking on new main". It
  then becomes "Checks passed" or "Check failed". Every other state
  keeps its words.
- **Check list.** Each check reads as today, for example "Result check
  of rolling at 1a2b3c4 on t14s". It adds one line naming what it kept:
  "Kept 212 checks from the check at 9f8e7d6, 40 from main at 5c6d7e8;
  ran 3".
- **Collapsed details.** These list each check by name with "ran",
  "kept from the check at 9f8e7d6" or "kept from main at 5c6d7e8". An
  entry kept across several moves names the check it ran in.
- **History.** A carried pass links to the original check's log by its
  commit short ID, as a reused pass is labelled today.

## Increments

Each increment is listed in landing order. Each lands with tests and
amends the documents named.

- **Forge-mode ready and the verdict manifest** (built).
  - td-builder: `ready --forge`, under `TD_CHECK_FORGE=1`, answers from
    none of the run's journals, memos, shell proof cache, tool slots,
    placement memos or cold-compile slot. It writes the per-check
    manifest, with each check's answer, key and times and each phase's
    time, to the pipe on its standard input. The manifest code joins
    `PREFLIGHT_RECORDER`.
  - td-recipe-eval: forge mode answers no check from the recipe-check
    memo, a deferral or the build-run memo, keeps its shell proof cache
    in the run's scratch, and prints each run check's key and phase
    times for the manifest.
  - td-forge: the adapter passes the pipe as `host-sandbox`'s standard
    input and stores the manifest in a new report section, `td-forge
    ready 2`, whose verdict line carries the manifest digest. The worker
    logs the manifest's totals, and the report page shows where the
    time went.
  - Tests: forge mode reads no journal, memo, placement memo or tool
    slot; a manifest names its run and refuses lines that would reframe
    it; a report binds its manifest's digest, tree, AGAINST and builder;
    the report's bounds.
  - Amends `CHECKS.md` ("Forge mode", "Preflight verdict journal",
    "Gate verdict journal", "Recipe-check verdict memo", "Host tool
    placement"), `BUILD-CACHE.md` ("Shell proof cache") and
    `td-forge/DESIGN.md` ("Optional ready runner", "Shared ready
    reports").
- **Warm images of main.**
  - td-builder: the warm verb.
  - td-forge: the worker's warm job, the two extra disks (the verdict
    half mounted read-only by PID 1), keying, budget, retention, chain
    restarts, `set-main` detection, preemption and stamping.
  - Artifacts: the ladder, the crate cache and the work-skipping memos;
    no Cargo targets yet.
  - Tests: the KVM qualification with a cold and a warm pair; a PR
    guest's writes never reach either half; the verdict half cannot be
    written from the job; a missing or mismatched image falls back to
    cold; a builder change starts an empty chain; a rewritten main
    discards the images by ancestry, including a rewrite that happened
    while the worker was offline.
  - Amends `td-forge/DESIGN.md` ("Disposable td guests", whose "no
    reusable build output" becomes this rule; "Guest size"; "Desktop
    worker"), `td-forge/OPERATOR.md` ("Run checks in disposable td
    guests", where the warm budget replaces "cold builds"),
    `td-forge/DEVBOXES.md` ("Builder enrollment and capacity") and
    `BUILD-CACHE.md` (a section for the warm image).
  - `TRUST.md` gains a "Check caches" section under "Control plane",
    stating:
    - the provenance rule;
    - that a check cache is zone-two state written only by guests
      running reviewed main under the same verdict inputs and builder;
    - that a ladder hit there is the declared derivation's output by
      trusted provenance, not by content, so principle 1 holds, and
      that chain restarts bound how long a defective main commit's
      output survives;
    - that no check cache feeds a release, an image or main-integration.

    The host-sandbox runner's `--build-cache` follows the same rule and
    is described there too.
- **Main verdict import.**
  - td-builder: forge mode imports the warm image's verdict half, and
    its deferral weighs only those passes. A scanned set of documents
    no test, build or check reads stops blocking journal comparisons.
    The importer, and the recipe-checks gate's parsing of
    td-recipe-eval's verdict, skip and deferral output, join
    `PREFLIGHT_RECORDER`, and manifest entries gain main origins. Gate
    and recipe-check entries name their own recorder digest.
  - td-recipe-eval: forge mode reads the recipe-check memo, build-run
    memo and shell proof cache from a read-only path and never answers
    from its writable copies.
  - td-forge: no change.
  - Tests: a PR touching only the builder clears engine-keyed crate
    commands from main's passes; a planted journal on a PR's own disk
    is ignored; a landing touching only AGENTS.md keeps comparisons.
  - Amends `CHECKS.md` ("Forge mode", "Preflight verdict journal",
    "Deferral to main") and `BUILD-CACHE.md` ("Shell proof cache").
- **Incremental result check.**
  - td-builder: `ready --prior` takes reports and weighs each entry
    against its origin. It drops any origin whose main is not an
    ancestor of AGAINST, whose recorder digest differs, or whose
    candidate tree does not rebuild by replaying D.
  - td-forge: the `incremental` policy replaces `split` (principle 4)
    and the record stage. The forge sends the prior report. The PR
    states and check-list lines above are added.
  - Tests:
    - a main move that touches nothing the PR reaches reruns only the
      always-rerun set;
    - one that changes an API the PR calls reruns the PR's crate;
    - one that changes a recipe beneath a PR-reached check reruns it;
    - two moves compare against the original tree, and a pass reused
      across warm links compares against the link that ran it;
    - a `set-main` rewrite drops the prior, even with the old objects
      still in the mirror;
    - a builder with a different recorder digest carries no recipe-check
      memo entry;
    - a deferred entry never carries;
    - a prefix gets no prior.
  - Amends `td-forge/DESIGN.md` ("Protecting main", "Durable
    preparations", "Check scheduling", "Approval", "Local landing",
    "Private review CGI", "Optional td policy"), `td-forge/OPERATOR.md`,
    `CHECKS.md` and `DEVELOPMENT.md` ("Rebasing after ready", for what
    the forge now checks at landing).
- **Suite verdict inputs.**
  - td-forge: the policy holds a verdict-input digest, a supply digest
    and the verdict version. CONTEXT binds the first and the last.
    Reports name the builder. The prior carries across builder and
    supply rotations.
  - Tests:
    - a source-only refresh keeps passing tickets passed;
    - a waiting ticket reruns only what the new builder's keys miss;
    - a stale worker cannot claim under the new suite;
    - a kernel change, a restored old digest and a verdict-version bump
      each expire every ticket.
  - Amends `td-forge/DESIGN.md` ("Protecting main", "Operator check
    results", "Disposable td guests") and `td-forge/OPERATOR.md`.
- **Cargo target reuse** (decided on measurement; see "Decisions").
  - td-builder: anchored checkout times in the warm verb and in forge
    mode.
  - td-forge: the artifact half's target trees.
  - Tests: an unchanged crate is not recompiled; a changed file, an
    added module, a deleted file and a changed directory each recompile;
    a guest clock set behind the warm job still recompiles;
    `target/release/td-builder` is the trusted builder.
  - Amends `BUILD-CACHE.md` and `td-forge/DESIGN.md`.

This document is removed in the last increment that lands, once its
content lives in the normative documents.

## Estimated timings

**These are estimates, not measurements.** They come from the t14s
guest runs (4,829–8,780 s) and the local figures (17 minutes cold
journal, 7.6 minutes with engine-keyed reuse). Guest overhead (boot,
staging and report) is assumed at 2–4 minutes, and the 16-vCPU guest is
assumed to compile at local speed once warm. How much of a cold guest
check is Cargo compilation is not yet known, so the before-Cargo-targets
figures are the least certain; a forge guest's manifest records it
(`CHECKS.md`, "Forge mode").

| After | Full check of a new PR | After main moves | After a builder or source refresh |
| --- | --- | --- | --- |
| Today | 80–146 min | `split`: record-only, a few minutes and unsound for semantic conflicts; `candidate`: 80–146 min | 80–146 min for every pending PR |
| Forge-mode ready and the verdict manifest | Unchanged | Unchanged | Unchanged |
| Warm images of main | 25–45 min; the first warm job per chain 80–146 min, later ones 15–40 min | Unchanged | Unchanged, but warm: 25–45 min |
| Main verdict import | 15–30 min for a narrow PR; 25–45 min for one reaching the builder, engine and recipes | Unchanged | 15–45 min |
| Incremental result check | The same, with no separate result guest on the first ticket | 3–14 min with an empty intersection; plus the intersection's own time otherwise | Unchanged |
| Suite verdict inputs | The same | The same | Passing tickets: no rerun. Waiting tickets: 3–45 min, rerunning only what the new builder's keys miss |
| Cargo target reuse | 10–15 min narrow; 20–30 min broad | 3–14 min, with a faster intersection | 3–30 min |

The warm job's cost is the worker's idle time, not a PR's wait. It is
paid once per main head the worker sees while idle, plus one cold warm
job per chain restart.

## Decisions

The owner settled the questions this proposal left open:

- **The result check is incremental.** After main moves, the result
  check is the incremental check, sound within the reader graph, not
  `--record-only`.
- **`incremental` replaces `split` outright** (principle 4). td is
  `split`'s only user, so no generic copy stays.
- **Cargo target reuse waits for measurement.** Everything else lands
  first. Whether the anchored-time increment lands is decided from the
  guest's measured Cargo share, which the first increment's manifest
  records: a Cargo command's wall time and the compile time Cargo
  reports.
- **Deferral stays in forge mode**, weighed only against main's warm
  passes, as proposed.
- **Chains restart after seven days or 64 links**, whichever comes
  first.
- **A separate guest account for PR code is a separate follow-up**, not
  part of these increments (see below).

### When fast checks are solved

Fast checks count as solved when, measured on the builder, a full check
of a typical integration branch takes under 30 minutes and a check
after main moves takes under 15 minutes, and both hold for a week. The
manifest's phase and check times, the worker's per-job timing line and
the report page's "Where the time went" are how those figures are read;
`CHECKS.md`, "Forge mode", says where each appears.

Two further points are noted here:
- **Untrusted code shares an account with the builder.** PR code runs
  under the same guest account and PID namespace as the trusted builder
  and the adapter. The manifest and `ready`'s exit status therefore
  both rest on the provenance rule, not on isolation (see "Verdicts in
  the guest"). Running untrusted code under a separate guest account,
  away from the builder and the adapter, would strengthen both. It is a
  separate follow-up, and probably the most valuable hardening of the
  landing gate.
- **Fetching a PR's new pins.** A PR that adds a pin fails offline until
  the operator refreshes sources. The fetched bytes would be poison-proof
  by content address. But the fetch itself reaches a URL the PR chose,
  so this proposal leaves it to the operator.
