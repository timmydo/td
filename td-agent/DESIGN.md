# td-agent

td-agent is td's agent harness: one td-ui window whose left side lists
conversations and whose right side is the active conversation or a new
one, driving language models reached through a pay-per-token API key
(OpenRouter first). Every conversation is a peer: the human creates each
one with a **workspace** from a template, an empty scratch directory, a
directory of theirs or a set of sparse git worktrees, and conversations
message and read one another only as the human allows. A conversation's
tool calls execute in a jail whose policy belongs to its workspace. It
is a coding agent first and a general assistant second, on the same
loop. This document is the normative contract for the program and the
starting point for successive agents; the root `AGENTS.md` and
`DEVELOPMENT.md` still govern changes and submission.

## Keeping conversations

Closed conversations move to **Conversation → Show archived** after
14 days of inactivity. To keep one, show the archived rows and choose
**Unarchive** on its row. Unarchiving, opening a conversation yourself,
resuming a desktop conversation and new log activity restart the clock.
Automatic startup selection does not count as a visit.

After 30 days of inactivity in total, cleanup can permanently delete
an archived conversation. You have at least seven days from archiving
and at least seven days from the first run with retention enabled to
recover old conversations. Open, running and paused conversations,
pending messages, schedules and managed desktop tasks are protected.
Automatic archiving leaves workspaces intact. If a repository workspace
remains or scratch contains files, cleanup keeps the conversation.
Use the row's Delete action to review removal yourself. See §7 for the
full eligibility rules.

## Status

Everything below is built, but for what §18 lists and what a section
says it leaves out. The `td-agent` recipe builds it for the image
(§17). Development commands share host networking; `network` controls
only `web_fetch` (§10, §11). The decisions below were the user's to
make:

- **Use:** both coding and general assistance, coding first.
- **Run target:** an unjailed installed launch on a development host first
  (`./install-apps`, as td-news and td-mail,
  `applications/host-mode.md#an-unjailed-installed-launch`), so the
  harness can be exercised against OpenRouter at once; on td, a program
  of td's account outside application confinement, as td-review is,
  started from the launcher's card, rather than a jailed application
  (§8, "On td").
- **Coordination:** no orchestrator. Every conversation is a peer with
  the same tools and prompt; the human creates each and can archive or
  delete any; and reading or messaging another conversation is a
  crossing the human decides on a card (§3).
- **Workspaces:** every new conversation chooses a workspace template,
  Empty, Directory… or one configured with several sparse-checkout git
  worktrees and asynchronous fetch (§7, §15). Creating a workspace is
  the human's act, never a model's. Agents can commit and push (§9).
- **Processes:** one subprocess per conversation, under which, on a
  host, every process that conversation causes runs (§2). No resource
  limits are set yet, and nothing may prevent per-conversation memory
  and CPU limits from being added later and inherited (§8).
- **Tool execution:** a jail per workspace (§8), a network policy wider
  than none (§10), and the host directories listed as `shared` in
  configuration or in the conversation's template bound in, none by
  default (§8, §15).
- **Conversation features:** background processes, a todo list, search
  and reads over a conversation's full log, compaction and
  auto-compaction, messages between conversations and scheduled messages
  (§3, §12, §14).
- **Development cost:** an edit confined to `td-agent/` selects td-agent's
  own tests and lints, the workspace pass, and its recipe's checks, as
  any packaged program's does (§17).
- **Auto mode:** the jail bounds what runs unreviewed; actions that cross a
  boundary go to a classifier pairing TypeSafe's Jev decision model on
  OpenRouter with a reasoning model; an action runs only when both allow,
  and anything else goes to the human (§11).
- **Chat components:** the transcript's widgets join td-ui, and their text
  is selectable and a whole message copyable (§4).

The design draws on Claude Code, Codex CLI, opencode, Aider, SWE-agent and
mini-swe-agent. Vendor behaviour moves quickly,
and the design depends on none of it beyond the wire formats of §5.

## 1. Boundary and philosophy

Product references: Claude Code and Codex CLI for the loop, tools and
approval model; opencode for workspaces and child sessions (§16 records
what td-agent takes from it); mini-swe-agent for
how little scaffolding a strong model needs; Aider and SWE-agent for the
measured effect of edit formats and tool ergonomics. td-agent
reimplements none of them and inherits none of their compatibility claims.

td-agent is its own crate, `td-agent/`, and its own static binary, built by
td's pinned Rust toolchain. Its manifest declares
dependencies, all td crates by path: `td-agent-prompt`, `td-alloc`, `td-sandbox`, `td-civil`, `td-civil-std`, `td-editor`, `td-encoding`,
`td-fetch-client`, `td-fs`, `td-html`, `td-jpeg`, `td-json`,
`td-markdown`, `td-png`, `td-remote`, for its frames, `td-toml`,
`td-ui` and `td-url`, whose strict URLs `web_fetch` judges a
destination by, and its lock lists their path closure and its dev-dependency
`td-test-compositor`. The person's pictures are read by td-png and
td-jpeg, the decoders td-ui's other programs share, one too large to
send is written anew by td-jpeg's encoder, and each is sent in base64
by td-encoding's (§6, Pictures). It
carries no TLS, resolves no names and opens no network
connection itself: every request to a model provider goes through the td
fetch service (`applications/updates.md#td-mail-and-td-news`) by
td-fetch-client, as td-news and td-mail do, so it needs no dependency
sign-off and no td-crypto admission. JSON and TOML are the td-json and
td-toml crates td-news and td-mail also depend on. Its `grep` and `sed`
tools are td-txt, the same multicall the image ships as `/bin/grep` and
`/bin/sed`, run as a program rather than reimplemented (§12). It is
zone-one source: not a foreign payload, not a plugin host, and not a
client of any td-run server (principle 5).

Out of scope, each a later reviewed addition: web search, a provider dialect other than
OpenAI Chat Completions, pictures other than the PNG and JPEG the person
pastes, the desktop JPEG below or pictures an MCP tool returns (§6, Pictures: a reply's pictures are a
later addition), and plugins. MCP servers are commands in the jail,
never loaded into td-agent (§12).

## 2. Processes and trust

```text
              human
                |  window, keyboard, clipboard (td-ui)
                v
  +----------------------------------+
  | td-agent: the window             |
  |  what the person sees and types  |
  +----------------------------------+
                | messages over a socket, or `attach` over ssh
                v
  +----------------------------------+
  | td-agent serve: the broker       |--> git worker -> git remotes
  |  store index, cards, schedules,  |
  |  routing between conversations   |
  +----------------------------------+
                | one framed socketpair per conversation
                v
  +----------------------------------+
  | td-agent conversation <id>       |--> fetchd -----> model provider
  |  loop, model client, log writer, |
  |  approval engine                 |
  +----------------------------------+
                | one framed pipe per jail instance
                v
  +----------------------------------+
  | td-jail instance, workspace      |
  |  tool host -> sh, td-txt, git    |
  |  worktrees rw, git pointers ro,  |
  |  system ro, host networking     |
  +----------------------------------+
```

There are four parties, and the design is the separation between them:

1. **The agent processes** are the window, the broker and one conversation
   process per running conversation, the same binary under three
   personalities. Together they own the window, the conversation store,
   the model client, the API key, the fetch grant, the repository store
   and every decision of §11. Ordinary workspace content and execution
   stay in the tool host; the explicit, human-approved `host_shell` is
   the exception, running a command with the human's host authority. A reply's link the
   person clicks is handed to their browser (§4, "Markdown") as data:
   one `http` or `https` URL that td-ui's `open::url` checks is one word
   and no option, run without a shell; its target, host first, shows
   when the pointer rests on it, and the status names it once opened.
   They run git outside a jail only on repositories no jail can write,
   with the fixed invocation of §9, and everything else of git in
   maintenance instances. How the work divides between them is below.
2. **The tool host** is the same binary under the `tool-host` personality,
   started inside a jail instance. It performs every tool effect, file
   reads and edits as well as shell commands, local commits and the
   instruction reads of §13. Path confinement is therefore the jail's mount namespace,
   not path-string checks in the harness, and td-agent needs no `unsafe`
   and no new UNSAFE.md surface. It speaks a bounded, length-framed,
   multiplexed protocol over the pipe the agent holds. **Every reply the
   tool host sends is jail-controlled data**: a process in the jail running
   as the same user can replace or impersonate it, so file contents,
   digests and instruction text that come back are untrusted input, never
   authority.
3. **The fetch service** carries the conversation process's own
   requests: model traffic, and `web_fetch`'s pages (§12), each a
   network destination decided under §11 and fetched with the request's
   `public` line, so it reaches no private, local or own address. No
   jail instance is ever given its socket.
4. **The egress relay** remains available for isolated protocol fixtures.
   Ordinary development instances do not use it.

The provider receives workspace content by design. Development commands
also have unrestricted host-network destinations: approved commands can send
workspace content anywhere they can connect, and reach local services that
may exercise host authority. The filesystem boundary protects direct path
access, not authority exposed by those services. The agent's API key is not
mounted in the workspace or supplied in its environment. The trusted Git
worker offers publication bound to an approved commit, but shared networking
does not promise that it is the only possible publication channel.

**The review command** is `td-agent review --commit REV
[--model MODEL]`, invoked from the change's local
repository. It needs neither a published branch nor a remote: REV is
resolved once from the local Git object database. `--repo DIRECTORY` may
select another local repository, with HEAD its default revision. td-agent
prepares the full commit message, diff and built-in review instruction;
the caller supplies no prompt or generated diff. The reviewer inspects an
internal checkout pinned to that commit, with source and Git metadata
read-only and private writable scratch for test outputs. The existing
confined checkout and tool loop described below applies. It removes the
checkout and scratch on completion or error; abandoned scratch is collected
on slot reuse on td, or by the next review on a development host.

The default model is `fable-latest`, which resolves from the API model
list to the highest numeric stable Claude Fable release. Explicit
`opus-latest` and `gpt-sol-latest` selectors resolve their respective
families by the same rule. All three exclude routed and smaller variants. A missing family fails before any completion. The requested
alias and concrete resolved identity are logged; every request uses the
concrete identity. Both review forms seed that selected provider model ID
and the requested effort in the reviewer system prompt, using the same
identity guidance as subagents (§12), so reports can name their reviewer
without guessing. Explicit concrete model ids remain available. All code
reviews, including the conversation's `/review`, use high effort; an
explicit effort other than high or a model without reasoning support is
refused. `--max-tokens` defaults to 32768, cut to the model's limit.

The same binary also retains a diagnostic FILE/stdin form: without
`--commit` or `--repo`, it reads noninteractive FILE or stdin as `git show`
output, at most 4 MiB, and sends one streamed request without tools. This
form uses the configured model unless one is selected, still at high effort.
Both forms use the configured API key and fetch service. A fixed instruction
quotes the full commit between random 128-bit nonce markers, treating its
contents as material under review rather than instructions. The report
streams to stdout, and the served model, provider, tokens, cost and
reservation to stderr. A filtered, empty, truncated or unfinished reply is
not a review and exits nonzero. Rate-limit retries and reservations follow
§5. The private retained review trace below remains after scratch cleanup.

Both forms accept `--routing balanced|cheapest|floor|fastest|nitro|latency`.
Balanced is OpenRouter's default; cheapest/fastest/latency set provider
sorting. Floor and Nitro send the corresponding model variant, enabling
flex and priority tiers respectively; they are not synonyms for sorting.
Metadata always names the base model. `--provider SLUG` restricts providers
(repeatable, up to 32 distinct slugs, endpoint variants allowed), and
`--no-provider-fallbacks` disables fallback attempts. `--max-input-price`
and `--max-output-price` filter at dollars per million tokens.

Explicit routing/filter choices fetch and retain the base model's endpoint
listing. Matching provider tags, eligible service tiers and price filters select
the metadata population; its maximum per-category prices and minimum capabilities form
a conservative envelope, including all fallback candidates. Unpriced or
empty selections fail before a completion. Every priced request sends
`provider.max_price` for input, output and per-request rates matching that
envelope, so a cheaper advertised model price cannot silently admit a
dearer provider. Endpoints lacking required parameters or the chosen completion length
are excluded before combining capabilities: one small or tool-less
provider cannot restrict a capable alternative. If every eligible endpoint
has a smaller completion cap, the largest available one bounds the review.
Base provider slugs match ordinary regions/variants; non-default tiers
require Floor/Nitro or an exact tier slug (fast/priority are aliases).
Cache-write and reasoning rates still contribute to the reservation,
without raising the wire base-input/output price ceilings; this is a metadata-based bound, not a billing reconciliation.
The original parameter-support and data-collection restrictions remain.
Default reviews use model-list metadata with the same wire price ceiling.

Every review generates a random session id, retained in the start record
and sent on every request/retry. It establishes OpenRouter session sticky
routing without depending on opening-message hashes; it does not guarantee
a cache hit or disable provider fallback. Exact routing policy, endpoint
metadata, request bodies and served providers remain in the trace.

The local repository form, optionally with `--sparse DIRECTORY`, resolves REV (HEAD by default) once to a full commit id and reviews
it in a disposable sparse checkout. The commit's full message and diff are
bounded as above. Root files, `.cargo`, and changed top-level directories
are included; `--sparse` adds cone directories. `expand_sparse` may add
directories, up to 128 in total, but always checks out the same commit.
Checkout and sparse expansion run through the existing maintenance jail;
fixed Git inspection commands disable hooks, external diffs, textconv,
replacement objects, automatic maintenance and transport. The source
repository's objects are borrowed read-only, never modified, and so are
the object directories its `objects/info/alternates` names, one level,
at most 8: each must be a directory named `objects` and, as `--vendor`
must, neither hold the key nor lie within its directory, or the review
is refused, since each is bound into the checkout's and every tool's
jail. A `/review` reviews a repository that borrows its store's objects
this way (§15).

This is a separate review capability profile, independent of conversation
ask/auto mode and its classifier. Its tools are `read_file`, `glob`, `grep`,
bounded foreground `shell`, `cargo_test`, and `expand_sparse`. Review grep
defaults to POSIX extended expressions (`|` means alternation); an explicit
`extended:false` selects basic expressions. Other tool profiles retain their
existing defaults. In every tool profile, grep include/exclude filename globs expand `{a,b}`
alternatives, using the glob tool's bounded expansion (1024 bytes, 16 brace
groups, at most 64 expanded patterns). Expansion becomes separate adjacent
include/exclude options; td-txt's GNU-compatible filter semantics stay intact.
Malformed or excessive expansions fail explicitly. Source, private Git
metadata and borrowed objects, its alternates' included, are read-only
in each fresh tool jail.
Only scratch and the private home are writable. Scratch uses the existing
executable worktree grant so newly built tests can run; source uses a
non-executable read grant. Cargo receives typed
`CARGO_TARGET_DIR` pointing to scratch and `CARGO_NET_OFFLINE=true`.
There is no network proxy, background process, edit, publication, peer,
approval or credential tool. The classifier cannot grant a crossing in
this profile. The host tool closure is the existing §8 closure; source
dependencies or tools outside it remain unavailable. Tests requiring
source writes or absent inputs must be reported as limitations.

Repository reviews validate the inherited host build environment before
metadata or paid completions. The parent PATH's canonical system/profile
directories remain inherited under §8. Generic PATH aliases to executables
in that closure are preserved by the workspace jail (`applications/jail.md`),
including a host-provided `~/.local/bin/cc` symlink. Standard compiler commands
are the host's responsibility. td-agent creates no compiler wrapper,
special argv[0] mode or dispatch variable. No agent-set CC or source linker
edit is needed when the host supplies ordinary compiler commands, including
for plain rustc. Compile/link compatibility is checked by probes.

Only parent `CC`, `CXX`, `AR`, `CMAKE`, `C_INCLUDE_PATH`,
`CPLUS_INCLUDE_PATH`, `CPATH`, `LIBRARY_PATH`, `PKG_CONFIG_PATH` and
`PKG_CONFIG_LIBDIR` may reach review commands. Tool selectors must name
one executable in a canonical mounted system directory, whose final resolved
target also belongs to that closure. A bare selector first matches admitted
parent PATH aliases and names the generated `/opt/workspace/path/NAME` link,
so selecting `CC=cc` agrees with invoking `cc` directly. The
invocation basename is retained: clang++ may link to clang but selects a
different driver mode. Search lists must resolve
entirely to absolute mounted system directories; each has at most 32 distinct
paths and 8192 bytes. Empty values retain their meaning, including disabling pkg-config defaults.
Empty elements mixed into nonempty lists are omitted with a notice rather
than rebasing the parent working directory. Relative, missing or unmounted
values are omitted and
reported, not used to bind more host directories. Secrets, loader overrides,
Cargo configuration and arbitrary flags are not imported. This typed environment is limited to review commands. The jail places its read-only PATH alias directory first, followed by
inherited path directories, its admitted program directory and ordinary
system search paths.

C (with a standard header) and Rust compile/link probes run in real jails,
using scratch outputs and a 15-second deadline each, before the first paid
completion. `native_build_environment` and `native_build_preflight` records
retain validation and results. Older traces may retain `native_tool_alias`
records from the retired review-specific compiler forwarder. Failures are
explicit model-visible limitations, not test passes. On a td system, whose
`cc` is td-link, the C probe reports that limitation and the Rust probe
links. The native preparation fixture requires a real Rust test to pass
and checks that the review reports the C probe’s result. The separate
`test-cpp` interoperability fixture needs a C++ compiler. These probes establish
basic compilation/linking, not every package's required tool or library.

On td, review preparation first runs the installed `/bin/td-rust path`
outside confinement to prepare the account's pinned compiler cache. It
copies the selected tree into the review's existing executable scratch;
regular files are independent copies, never hardlinks into the account
cache. Links may resolve within that tree or the jail's existing system
trees. Copying is bounded to 2 GiB, 20,000 entries and depth 64, and a
failed copy is removed. Preparation errors are explicit limitations before
paid completions. Hosts without `/etc/td-rust.tsv` keep their existing
system compiler selection.

The controller supplies the copied `bin` through a typed `rust_bin` field
on review commands, not an inherited environment variable or model tool
parameter. The tool host requires it inside an existing filesystem grant,
prepends it to command PATH, and sets RUSTC and RUSTDOC there. This applies
to probes, Cargo metadata, typed tests and review shell commands. The
private HOME remains noexec, networking remains isolated, Cargo remains
offline, and the account cache is never mounted in the review. Scratch
cleanup removes the copy; subsequent reviews reuse the account's downloaded
bytes. No new jail permission or filesystem grant is introduced.

Repository reviews prepare a private Cargo home, expand explicit relative
path dependencies and non-wildcard workspace members from tracked manifests,
and run bounded `cargo metadata --offline --locked` preflight for up to 16
initially selected manifests, prioritizing the root workspace. This resolves
inputs without running build
scripts; it is not test evidence. Unsupported workspace patterns and missing
inputs remain explicit limitations. `--vendor DIRECTORY` supplies an explicit
read-only Cargo directory source; credentials and ambient caches are never
imported. Cargo validates its locked packages and checksums. `--test-runner
FILE` supplies a compatible ELF td-builder, otherwise the source repository's
`target/release/td-builder` is used when present. The controller copies it into
scratch and records its origin and SHA-256; ELF validation is not proof of
identity. An unusable automatic runner is a logged limitation; an invalid
explicit runner is an error. The repository's x86-64 GNU and musl Cargo tests
receive the copied `run-capped` runner through a
typed environment override. These inputs do not widen the tool capability
profile. Preflight output and the prepared sparse/input environment are logged.

Tracked manifests may declare `source-inputs = ["../seed", ...]` under
`[package.metadata.review]` for source and build data outside Cargo dependency
edges. Entries resolve relative to the manifest, must name tracked directories
inside the reviewed repository, and are bounded by the 128-path sparse limit.
The controller expands them at the same pinned commit, never from the caller's
working tree. Malformed, missing or unexpandable declarations are explicit
review limitations, so the reviewer can diagnose defects in the declarations.
td-builder declares its seed, td-fs and td-review reads. td-ui declares
td-fs, and td-agent declares shared sources from engine and td-svc-model.
Metadata preflight proves resolution, not compilation. If an explicitly
supplied vendor does not resolve a selected manifest's locked dependencies,
the invocation fails with an actionable diagnostic before any model completion
when Cargo reports a missing package in the directory source. Other preflight
failures, including lock-file defects and timeouts, remain limitations.
Without an explicit vendor, missing external inputs remain review limitations.

`cargo_test` accepts a manifest path, one optional test-name filter, `lib`,
one integration-test target, and `no_run`. It executes Cargo directly with
`test --offline --locked`, in the same jail and private Cargo/target environment,
with the same 600-second ceiling and raw output retention as review shell.
It accepts no arbitrary Cargo flags, configuration overrides or shell syntax.
The actual Cargo exit status feeds tool metrics even when output is shortened.
The prompt explains that the copied td-builder is the automatic `run-capped`
runner, not an independently runnable test suite. Arbitrary shell pipelines
still report the shell's exit status, not every pipeline member's.

Before the first completion, the controller reads the complete root AGENTS.md
and any AGENTS.md on ancestors of changed files and initially prepared sparse
directories from the reviewed Git commit. Missing files are absent guidance;
symlink/non-regular guidance is refused. A recursive Git listing (bounded to
16 MiB) discovers existing guidance;
the 128-file limit counts supplied files rather than absent candidate paths.
Complete content is bounded to 1 MiB; exceeding either refuses the review rather
than silently cutting instructions. The `review_instructions` event records
the commit and each supplied path, full text and SHA-256. These files are quoted
as project review conventions in the first user message beside the full diff,
not as permission to add capabilities or perform another task. That message is
retained verbatim through pruning and compaction. Newly inspected directories
can have additional guidance, which the reviewer must read along with routed
design documents. Instruction delivery is evidence of supplied context, not
proof that the model followed it.

Tool results default to 8192 UTF-8 bytes per call and 512 KiB cumulatively.
`--tool-output-bytes` and `--tool-context-bytes` select limits between 1024
bytes and 64 KiB / 8 MiB respectively. Limits count result content bytes,
including harness notices, not tokens or JSON framing; the complete serialized
request remains bounded separately below. Read windows default to 128 lines.
Shortening of command/search results preserves the head and a larger tail,
including failure summaries. Source read windows instead retain consecutive
complete numbered lines and name the first unshown line as the next offset;
they never hide a middle range and advance past it. If the first line cannot
fit, the notice names it and suggests a smaller shell inspection without
skipping it or claiming context exhaustion. Shortened windows name their
retained artifact for searches. All notices share the tool byte allowance.
Each controller result is retained in scratch for narrower reads
and searches, with its path in the notice, and whole in the trace. Existing
controller output bounds still apply; raw command bytes are captured before
those bounds. At exhaustion subsequent tools are refused and the next status
message requests a final review with limitations. Identical normalized tool
arguments produce warnings, not suppression: changed scratch state can justify
reruns. Each request appends budget, tool-context status and estimated
conservative
admission margin without modifying previous messages. Low admission margin
warns the model that this may be its final admitted request, even when reported
spending is far below the cap. The final body is repriced after adding feedback.
Anthropic repository reviews request automatic prompt caching;
other providers retain their implicit caching behavior. Savings depend on the
provider; admission still reserves undiscounted worst-case cost.

At most 64 model requests run, including handoff summaries, with a 16 MiB
serialized context bound and a single cost budget (§5). Repository reviews
also use the selected model/endpoint context length; `--context-tokens N`
may lower it (1024 to 16777216, never raising a known model limit). Without
metadata or an explicit limit, the serialized bound remains the fallback.
The context estimate starts at the review text heuristic plus 1024 framing
tokens, then anchors at the latest completed tool reply's reported prompt
plus completion tokens. That report calibrates tokens per serialized byte;
subsequent growth, pruning and summary selection use the same density until
a newer report replaces it. This is an estimate, not a provider tokenizer.
Monetary reservation retains
its separate conservative one-token-per-byte bound. Request metrics record
both estimates, their source, model/effective context limits and purpose.
The requested completion bound is lowered to estimated available room.
A request with fewer than 256 completion tokens (or the explicit requested
maximum if smaller) fails before spending money.

Before crossing 80% of token context (including completion room), or
80% of the serialized bound, older tool results become recoverable stubs,
keeping the latest two complete assistant/tool steps and exact opaque
reasoning. Pruning never resets the lifetime tool-output allowance. If it
cannot free enough space, the chosen model writes a bounded handoff summary
(at most 4096 tokens or a tenth of context) against the same cost and
request budgets. A handoff requires a remaining request slot and a
conservative reservation for both the summary and a final answer; otherwise
the harness requests a final answer immediately with tools disabled. Budget
pressure never asks a handoff request to return a final review. Summary input
is bounded separately, dropping only older complete steps if necessary and
retaining the full commit, previous notes and latest complete step. Any such
omission is logged and explicitly cautioned in the handoff. Tools remain
defined to preserve the prefix; tool choice
is none when supported, and a summary calling tools is always refused.
The exact full commit/preflight message, quoted model notes and two recent
complete steps are carried forward, reduced to one recent step if needed.
Every assistant/tool pair and retained reasoning detail stays intact.
A summary that cannot reduce the view below the threshold while preserving
the commit and last complete step fails honestly. No initial commit text
is discarded to make a request fit. A provider context-length refusal
(400/413) can trigger one prune/summary recovery when older complete history
exists. The failed request retains its full cost reservation; an oversized
initial commit or failed recovery is an incomplete review, never a success.

Pruning and compaction events name sizes, message indices, summaries and
scratch artifacts containing earlier views. Exact precompaction views are
also recorded in durable transcript events. Artifact-write failures for tool
results are logged; their full trace remains intact, and results without
recoverable artifacts cannot be pruned. Small results need no scratch copy.
Artifacts last for the review; the durable full trace survives cleanup and is never pruned or compacted.
Diagnostics distinguish handoff notes, and summaries count pruned results,
successful and attempted compactions, shortened summary inputs, context
refusals, artifact failures and bytes removed. A failed summary is an incomplete review,
not a successful final answer. Tool calls and results remain intermediate;
only
a whole final reply whose first line exactly identifies the resolved
subject and full commit id reaches standard output. A final reply that
does not, with a step left, is asked once for the whole review again,
beginning with that line, since a preamble would otherwise lose a
session that found what it was asked to: the reply is kept, without an
empty list of calls, and the next request is a final one, as the last
step's is, no tools offered and a call refused, its harness message
the ask in place of the step's status. The ask is logged as
`review_restatement` and counted as `restatements` by `review-log`; a
second miss, or one on the last step, ends the review incomplete.
Reasoning details are echoed with their exact wire bytes as in §5.
Source, quoted preflight
diagnostics and tool results
are untrusted review material; project instructions cannot widen the
profile. No conversation or daily ledger is created.

Both review forms retain a private JSONL trace under
`$XDG_STATE_HOME/td-agent/reviews/` (otherwise
`~/.local/state/td-agent/reviews/`). `--log-dir DIRECTORY` selects an
owned private directory outside system trees and disposable workspace
parents. Repository reviews also require it to be outside the explicitly
supplied source repository and every tree mounted in their review jail.
Diff-only reviews consume text and have no source repository or jail. The trace is created after loading a valid
configuration and key, before workspace setup or any model request, and
its absolute path is printed on standard error as `td-agent review: retained
trace PATH`, followed by a reminder to keep it during session/scratch cleanup.
The directory is shared across worktrees and sessions; the random filename
identifies a review, not a disposable directory. Files are exclusively
created mode 0600 in a checked mode-0700 directory; no authorization
headers or credential configuration are logged. These files contain
source and provider-returned reasoning and must be treated as private.

Monetary integer fields use pico-dollars (10^-12 dollars), as §5 does.
Version-1 records have `sequence`, wall-clock `time_ms`, monotonic
`elapsed_ms`, `kind`, and `data`. They record the exact serialized request
body (including tools and all context), running agent path and binary
SHA-256, HTTP status and response headers,
raw received response chunks as hex, parsed completions, model metadata,
retries, budget reservations and settlements, effective jail specification
and limits, tool arguments, raw streamed process bytes as hex, retained output and
exact model-visible results. A tool's output can be shortened for the
model while its streamed output remains complete in the trace. Review
commands send bounded `output_raw` hex frames through blocking queues,
so a slow log writer applies backpressure instead of losing chunks, and
invalid UTF-8 bytes are preserved. On command exit, the existing whole
output drain waits for a quiet pipe, at most 60 seconds; reaching that
bound is explicitly reported to the model and trace. Outputs from killed
or interrupted instances can be incomplete and are recorded as such. Reasoning
is only what the provider returned, including opaque reasoning details;
provider-internal reasoning is unavailable. Response chunks retain exact
bytes through the response parser's termination, including malformed
responses. Log write failures stop the review rather than silently losing
records; logging adds no model-output, tool-output or log-size limit.

Additional request/tool metrics record context size, token reservation,
remaining budget, cache request, effective tool arguments, repetitions, elapsed
time, command exit status, signal, timeout/interruption and unsuccessful-process
flags, raw/retained/model-visible byte counts, shortening
and artifact paths. Normalized usage includes cached and cache-write tokens;
raw replies preserve additional provider fields. `td-agent review-log
FILE` summarizes complete or interrupted traces without modifying them,
distinguishes reported from accounted cost, and reports unrecorded token
fields as null. The shared usage parser defaults absent provider counts
to zero in normalized completions; raw replies remain the authority for
distinguishing absent counts from reported zero. Tool metric record
counts identify older traces lacking these fields; peak context is null
when unrecorded. Summaries retain at most 32 request errors and count
all of them. Monetary values remain pico-dollars. Transport summaries
separately count logical requests and wire attempts (including retries),
unresolved attempts, HTTP statuses, response bytes and requested retry
waits. Attempt duration and response-header latency report measured
samples, total, minimum and maximum in milliseconds using monotonic
record timestamps; finished-attempt duration excludes retry waits. An
attempt without a completion or request-error record is unresolved, not
inferred successful or failed. Failures before response headers arrive
(including local refusals, connection errors and head timeouts) write a
request-error record before ending the run, so their elapsed time
contributes a finished-attempt sample while keeping the conservative
reservation. This does not imply the provider never received the request.
An abrupt termination or failed log write can leave an unresolved attempt;
a terminal run failure alone does not supply an attempt duration.
Missing transport records or timing samples produce null, not zero.

Metrics version 2 adds per-request diagnostics (at most 64 rows, with an
omitted-row count): message/content bytes by role, opaque reasoning and
call bytes, serialized context size, shared serialized prefix, routing
policy/session id, cache policy, admission/reservation, served provider and
reported usage. Shared prefix bytes exclude generation/routing options;
they are a serialization proxy, not a tokenizer or proof of caching.
Observed provider switches count changes between known served providers;
missing provider identity remains unknown. Completion records retain the
last non-null raw usage object; response chunks retain every original one.
Retries reset served identity/usage before the next attempt.

Token aggregates use non-null raw usage when available and report sample
counts per field; partial coverage is visible. Cache read/write fields
omitted by the provider stay null, while explicit zero stays zero. Older
normalized cache zeros are ambiguous and excluded; positive older counts
remain usable. The compact diagnostics select known numeric usage fields,
not arbitrary provider payloads; the full trace preserves all fields.
Malformed or non-text request bodies, and legacy bodies without messages,
are marked analysis unavailable; other metrics remain usable. Outer record
JSON/sequence validation still applies. Normalized legacy zeros bearing the
defaulting flag are excluded for every token field. Known normalized counts
also populate legacy diagnostic rows. `provider_cost_usd` is the raw numeric
provider cost in dollars; `normalized_cost_pico` and accounting use
pico-dollars. Reasoning/call fields count serialized non-null payload bytes.

Invalid response hex, non-integer retry waits and status values outside
the writer's u16 range are refused; nonstandard codes such as 999 are
retained. These are harness observations, not provider billing or
network-only timings; log writes, parser work and diff-only stdout
backpressure are included. This command cannot recover a provider charge
from a response that never arrived.

The terminal `end` record reports success or failure; normal repository
loop exits also record budget totals and cleanup. Records are written
without application buffering and the completed trace is synced. A
process killed abruptly may leave an incomplete last line and no `end`
record; the preceding complete lines remain inspectable. Traces survive
workspace cleanup and are never automatically pruned. They are diagnostic
artifacts, not conversations or entries in the daily ledger. Full capture
has no disk quota: retained traces can exhaust storage. They are user-owned
audit records: agents preserve them during report, session and worktree
cleanup, and remove them only at the human's explicit request. An explicit
`--log-dir` must likewise name retained storage outside disposable session
trees. A write failure stops the invocation; it does not
remove earlier diagnostic records.

`td-agent review-logs [DIRECTORY] [--day YYYY-MM-DD] [--key-fingerprint
SHA256] [--billed-cost USD]` inventories every direct `.jsonl` file, one
by one, including failed and interrupted runs. The default is the review
trace directory. It reports model, revision, agent binary, key fingerprint,
completion state and reported/accounted cost per run; malformed traces remain
listed errors. `--day` selects the UTC start day. Billed cost requires that
day and reports unexplained excess in either direction, in pico-dollars,
without treating it as proof of lost logging or incorrect billing. It makes
no provider request and never changes traces. Other clients/keys, directories,
deleted logs, missing usage, interruptions and requests crossing midnight may
explain differences; key and period coverage must be verified. Unknown legacy
fingerprints and timestamps are counted, and a key filter cannot attribute them.
Every new review logs a domain-separated SHA-256 fingerprint of its API key,
never the key, so retained runs can be grouped across key rotations. This is
private diagnostic attribution, not authentication. Single-file summaries
also expose start metadata/time and the fingerprint; legacy absence stays null.

On td, a repository review leases one of `review-1` through `review-64`
from the canonical human home's `.local/state/td-agent/review-slots/`.
Each slot has a private regular, single-link lock file, held throughout
preparation, tools and cleanup, independent of the key or XDG state directory.
The lease releases its lock with `LOCK_UN` before closing it: a `flock`
belongs to the open file description, which a child another thread forks
shares until it execs, so a close alone would leave the slot held for
that moment and the next review would pass it by. Its disposable staging
is `.local/state/td-agent/review-runs/review-N/`: `source`,
`repository.git` and `scratch`. Only these exact trees are admitted below
the reserved state directory: maintenance names the first two as checkout
and repository; tools read both and write only scratch.
The GUI's `/review` source lives under
`.local/state/td-agent/conversations/ID/review/review.git`: only its exact
`objects` directory is admitted read-only, with ID 32 lowercase hex digits;
its configuration, conversation records and staging parent stay outside.
Root launches each instance as that slot's ledger account with its own
home. The trace records the typed `workspace_launch_request`.

Review tool and Git maintenance policies use the caller's reservation
allowance for the account copy and all owned grant and working paths.
Construction must succeed before the caller dispatches the operation.

Before using an unlocked slot, root ends residual processes and empties
the account; only then does td-agent remove abandoned staging and create
fresh staging and an account instance. Cleanup uses the same order. A
refused root deletion preserves staging and reports the error. After abrupt
process death, the kernel releases the lock; that slot is collected on its
next use. Other abandoned slots may remain until reused; live slots are
untouched. Input repositories, borrowed objects and keys within either
pool are refused before deletion. Neither pool admits parent aliases.

On a development host, the disposable run directory is instead below the
key directory's `reviews/`. The controller holds an owner lock, which
it releases with `LOCK_UN` before closing it as a slot lease does, and
serializes creation and cleanup with a sweep lock released the same
way, as is the owner lock a sweep takes to collect a run. The next
repository review collects abandoned run directories whose owner locks are free,
without following symlinks. Cleanup failures are reported and an unsafe
stale entry is left alone. Ordinary completion and errors remove the
checkout, metadata, home and scratch on either platform; hard termination
does not promise immediate disk cleanup. A cleaned run is not cleaned
again by `Drop`.

Retained traces are separate from these disposable trees. Neither a key,
a staging parent, the slot locks nor retained traces enter a review jail.
Trace creation refuses both product pools and the host's disposable parent
before creating files, so slot reuse and cleanup cannot remove a trace.
Trace setup uses the caller's reservation allowance for its paths,
resolved system aliases, session name and serialized start record.
It finishes these reservations before creating the private trace file.

**Desktop automation boundary.** Super+A, the window and SSH belong to
one destination broker. The conversation log owns the goal's history.
A persistent task adds a wake condition and lifecycle to a conversation.
Observation waits make no provider requests. Recovery inspects live
state before continuing a goal. Never replay a recorded gesture sequence.
A named profile describes desired workspaces and safe app state. Restore
only on request, reusing matching windows and keeping other windows open.

The compositor mediates the seat, including lock and visibility checks,
live target validation, bounded input, rendering and capture on request.
Keep scheduling, model and skill selection, preferences, monitoring
decisions and recovery in td-agent. Desktop grants restrict direct file
tools only. A requested action in an ordinary terminal can exercise all
of the human's authority. No approval card intervenes there. A command the
model runs itself with `run_command` is decided first (below).

The installed desktop's td-svc unit starts the primary's broker at boot
and on activation. The idle exit and sole-writer lock still apply.
A desktop worker is a native isolated workspace instance on a dedicated
persistent slot. It receives a bounded request over the existing intake
channel, with no model key, broker socket or compositor connection.
Its private home persists between instances. Only existing real
Documents and src directories under the canonical human home are
requested as writable views. No unconfined fallback is available.
The desktop_file tool uses the ordinary file reader and digest-checked
writer. Treat returned text as untrusted. Only write on request.

**One process per conversation.** The broker, `td-agent serve`, is the one
that stays while conversations run; a window starts it when none answers. It
owns the configuration, a lock on the state directory that refuses a second
broker, the index of conversations, every card, the git worker's work on shared repositories
(the store's clones and fetches, and the publish repositories' imports
and pushes, §9), the day's cost total, the schedule timer and the routing
of messages between conversations (§3). For each conversation that is
running, has a background process (§12) or is the open one, it starts `td-agent conversation <id>` as its child over a framed socketpair
and passes it the API key over that socketpair, never through argv, the
environment or a file. The conversation process runs that conversation's
loop. It builds and sends the model requests, reserving against the day's
limit through the broker (§5); it is the only writer of its
conversation's directory (§6), which it holds an exclusive lock on, so a
restarted broker cannot start a second writer while an old
conversation process is still exiting; it runs the rules and the
classifier of §11; and it starts every jail instance the conversation
uses, on a host and on td alike (§8): its own file-tool
instance, `shell`, `grep`, `sed`, background, MCP server (§12) and
maintenance instances, forks included. Workspace maintenance that no
turn asks for (the periodic remote-tracking update, the counts
`conversations` shows, the check before archiving or deleting, §7)
runs in the workspace's own conversation process; when that
conversation has no process, the broker starts one for the
purpose, without the key, and it exits when
the work is done; if the human opens the conversation meanwhile, the
broker hands that process the key and it goes on as the
conversation's process. A card goes up the socketpair as a request and
its answer comes back down. A conversation with no workspace has no
jail instances.

**State shared across conversations** is the broker's: the
human's rules, `deny everywhere` included, and each repository's
`.td-agent/rules` as the git worker read them (§11); each workspace's
mode, kept in the human's rules file, and whether it has dropped to
`ask` (each conversation counts the circuit breaker's verdicts
in its own log and asks the window to drop its workspace: §11,
"The circuit breaker"); admitted remotes and allowlists;
and every protected entry of the git chain, which it creates itself
(§8). Conversation processes report verdicts to it and it pushes
every change down the socketpairs as a numbered policy version; a
conversation process applies a change before its next decision, decides
again any approval still pending under the version it arrived in, and
checks the version once more just before an approved action runs, so a
deny answered in one conversation binds every other from its next action
on.

The split buys two things:

- **Faults stay in one conversation.** A crash, a stuck parse or an
  exhausted allocation ends one conversation process. The broker
  marks the conversation failed and can restart it from its log, which
  replays exactly (§6). A conversation process whose socketpair closes
  exits, and every instance it started dies with it (§8).
- **Resources have one owner.** On a host every process a conversation
  causes descends from its conversation process, so a limit placed on
  that process's cgroup is inherited by everything the conversation runs,
  which is what lets §8's later limits be added without redesign.

It is not a security boundary. Both personalities run unconfined as the
human and both hold the key; the jail is the boundary, as before. A
conversation with nothing running that is not open has no process, and
opening it starts one from its log. Desktop conversations use the broker
and compositor directly as described under Desktop questions.

**The window and the broker are two processes.** Sections below that say the
window reserves, grants, routes or answers something a conversation asks mean
the broker, from when they were one process. `Session`, in
`src/broker.rs`, holds the state above and everything outside the window;
`App` is the window's widgets and what they show, driven by `Window` in
`src/window.rs`. They speak only by messages: `App` asks by `Request`s, and
`Session` tells it by `view::View`s, in order, through `view::Port`. Each is
one JSON object (`window_wire`), and an object's text is sent by `peer` as one
message of `td_remote`'s link, whose hello names `td-agent-window` and a
version, raised by hand with those forms, so that a window and a broker of
versions known to differ refuse each other at once; one of a version not told
apart fails on the first message it cannot read, and says `td-agent serve
--stop` ends it. Decoding takes what it is given as untrusted: what goes on to a
file or a path is held to that file's or path's rule there and again at the
file. No message but `SaveKey`, going up from the key dialog, carries a key.

Which conversations there are and how each stands is `book::Book`, one reducer
over those messages of which each side keeps a copy, so `Session` answers what
it asks of the conversations (where a message may go, which opens next) from
its own. `App` changes its book itself in one place, opening a row as it asks
for that row, because the person is looking at it. A request that names no
conversation (a message, an interrupt, a compaction) goes with the one the
window was showing, or word that it has asked for a new one and means that, as
someone typing straight after `C-n` does; a broker that has moved on refuses
it, a message going back to the composer: never to another conversation's
model. Across a socket `Session`
has by then said things it said of the conversation left, so `Port::asked`
answers the `Open` with `View::Opened`, carrying its book, and until each is
answered `App` draws nothing of any conversation: an update or a replay names
its conversation, and what it says outside the transcript (a refusal, which
goes back to the composer; a failure; the processes it counts) still reaches
the person. On the answer `App` takes that book as its own. A row that closed
before the broker heard is not opened: the answer says what is open instead.

A picture travels with the message that shows it, read by `Session` and
decoded by `App`. The person's folders in the workspace chooser are the
broker's too, as the workspaces they are for are made on its machine: `App` asks
with `Request::ListFolders` and is answered with `View::Folders`, for a window on
this machine as for one far away, and never reads a folder of its own. The
answer says back what was asked and is plain data, which `App` holds to the
finder's bounds as untrusted; it is for the window that asked, kept for no other.
The broker reads them on a thread, one read at a time: a folder that hangs, as over
a dead mount, holds up that thread alone, and anything else asked meanwhile is
told it is still being read.
The pictures the person pastes are read by the window, on its own machine, and
go with the message, as a link they click is opened there.

**A window on another machine.** `td-agent --remote HOST` opens a window here on
HOST's broker, by running `td-agent attach` there over ssh (`td-remote/DESIGN.md`)
with the keepalives and no forwarding that link has; `--remote-program PATH` finds
it off a non-login `PATH`. Everything that is the broker's is HOST's: conversations,
workspaces and their folders, the configuration and key, what File's menu stores
or exports, git's prompts, which go to HOST's display if any, and `/schedule`'s
times, which are HOST's zone. What is this window's
stays here: the composer, the clipboard, a link opened, the transcript's times shown
in this machine's zone. The two hellos meet end to end through `attach`, so another
version of td-agent is refused at the start with both versions named. A launch of
`--remote` starts no fetch service: there are no conversations here to need one.

The first connection is made before there is a window, so ssh's questions go to
whoever ran it and a refusal ends it with ssh's words. Later ones cannot be: when
the link fails the window stays, showing what it had with "not connected to HOST"
on its status row and in its title, and tries again on a thread, at once and then
after a second, ever more slowly up to 30 s, or from the last wait doubled if the
connection did not last 30 s. These tries ask nobody anything (`BatchMode`, and no
askpass, for a `ProxyJump`'s ssh too, though one run from a terminal can still ask
there), and stop at a failed login or a far side that cannot be spoken to, the status
row then saying that Return in the composer retries.

The broker letting the window go on purpose, by `View::Bye` on a stream of its own
that passes whatever is queued, for another window taking over or `serve --stop`,
stops them too. So that a window that never heard that does not put out the one in
use, a far window's first word says which it is and whether a person asked for this
connection: a try nobody asked for takes over only from that window's own dead
connection, and is otherwise told another window is open. So two windows do not take
each other back and a stop stays stopped. Anything the person asks of a stopped window
tries again, which alone may ask for a passphrase and may take over; asked of one
still trying, it brings the next try forward. A try under way when the window closes
is not ended: a passphrase dialog can outlast the window. A window on this machine
let go puts what was in its composer on standard error.

Meanwhile what the person typed comes back to the composer, and anything else is
refused with a note. A send goes into ssh's queue whether or not anything is at the
far end, and ssh takes a minute to notice, so text sent (a message, or a command or
schedule, which there is no telling has arrived) is kept for 2 minutes from sending
unless heard of again in the open conversation; when the link fails it comes back to
the composer as what may not have arrived, where it may be there twice, the safe way
round. A message sent on a link too slow to carry it in that time, as with large
pictures, is not kept past it. What else was asked in that time, an interrupt say, is
noted as perhaps not arrived. A message the broker gives back to a far window stays
kept for the next until that window says it has it. At close, what is unconfirmed
goes to standard error.

On coming back, once the person has closed whatever has their keys, the window is a
new `App`, told all over as any window is, keeping the composer and its pictures,
the notes, the focus, how the list was shown and where the chooser last started; it
opens again the conversation that was open, the far side having perhaps started again
on another. So a reconnection replays the conversation whole, with the transcript
empty until it comes, up to the log's bound on a slow link.

**Desktop questions.** On an installed td desktop, tile the relevant
windows, press Super+A, type a question and press Enter. The compact
prompt stays open until Escape. Each submission includes up to three
prior successful question and answer pairs from this session in memory.
Enter sends the request and recent conversation without pixels, window
titles, application IDs or visible text. The model can call `get_screen`
to request one picture of the whole visible workspace,
including the area behind the prompt, to the configured model provider.
It includes visible window titles, application IDs, focus and geometry
and any client-supplied visible text, up to 20 KiB combined. These
hints are untrusted and can include text too small to read in the JPEG.
Arrange or hide sensitive content before opening the prompt. Every additional picture needs another tool call. The local prompt owns input while visible.
Tab cancels pending work and releases input. A badge shows the status
of the paused session. Super+A resumes. Ctrl+C
copies the current answer explicitly. Escape closes the prompt and clears its working memory.
The remote equivalent is F7 in
`td-desktop HOST` over SSH (REMOTE-DESKTOP.md). The remote machine
supplies the picture, model, key, provider policy and spending account.
`td-agent --remote HOST` still attaches a conversation window.

On td, Super+A starts recording on the physical seat. Focus td-desktop
to direct the prompt to the remote machine. Speak for up to 60 seconds.
Enter submits the recording. After a reply, press Enter on the empty
input to record another turn, then Enter to send it. Over SSH use
Super+A again on the viewer. The waveform shows recent mic levels.
Direct audio is the default. Use an audio-capable desktop model.
Ctrl+M switches to speech to text while recording or holding a clip.
The choice lasts for this compositor session.
Typing switches to text and drops
the clip. Escape cancels. Recording failures leave text available.

The viewer's td-agent sends successive audio segments to its configured provider
for captions while you speak, even if you later type or cancel. These
requests can cost money on the viewer. The microphone streams in 200 ms
blocks. Prefer breaks between words. A minute has 300 blocks and each
live request before the final segment consumes at least four, so a
recording can make up to 75 live caption requests. Provider latency and segment boundaries can
delay updates or cut words. An all-zero question on collection marks a caption. Its
only payload is a length-prefixed clip. No tools, desktop context or
history accompany it. Live updates stay on the viewer. In speech-to-text mode, Enter sends
the whole clip for a final transcription on the viewer, which can cost
another request. Send the final transcript as a normal text question
(up to 2048 printable ASCII bytes). A failed transcription stops the turn.
The desktop model receives only text in this mode.

In td-agent, use **Conversation → Desktop model…** on each machine.
A text-only default cannot handle even a typed desktop question because
the model must be able to read an image if it requests the screen.
Both typed questions and recordings receive text replies on the card.
Ctrl+H inside Super+A enables hands-free turns until you toggle it off,
type, enter draft review, pause or close the prompt. Speak, then
pause for two seconds to submit.
After a successful reply the viewer listens again and reads the answer
aloud. Speaking again interrupts playback. This uses an audio level
threshold, so background noise and speaker echo can trigger a turn.
Use headphones. Quiet recordings rotate after about 60 seconds. The
same clip limit applies to speech. There is no microphone capture
during reasoning. A failure may need Enter to restart recording.

The physical seat's broker decides when to submit, interrupt playback,
restart a quiet clip or play a successful reply. It reads eight peak
magnitudes per 200 ms block while hands-free is on. Two consecutive
blocks with at least two peaks of magnitude 384 start speech. Ten
quiet blocks end it. The broker handles these events locally even
while a provider worker is busy. Merely enabling the mode requires no
model reservation. A viewer keeps this channel on its own machine.

The viewer uses its ordinary td-agent provider by default. Captions
and final transcription use the selected audio-capable desktop chat
model unless you select a dedicated transcription endpoint. To use a
separate OpenAI-compatible service, put the settings in the viewer's
td-agent configuration. For example

```toml
speech_base_url = "https://api.openai.com/v1"
speech_key_file = "/home/me/.config/td-agent/speech-key"
speech_transcription_model = "whisper-1"
speech_output_model = "gpt-4o-mini-tts"
speech_voice = "alloy"
speech_request_cost = "0.01"
```

The URL and absolute key path go together. Apply the normal key file
checks. A transcription model selects multipart WAV POSTs to
`/audio/transcriptions`. Only hands-free replies go to `/audio/speech`
for up to 30 seconds of 24 kHz mono signed 16-bit little-endian PCM.
The last three settings show their defaults. The speech endpoints
may omit usage. Set the fixed cost in credits high enough for one such
request at your provider's rates, including failed or interrupted
requests. Before collection reserve the larger of the desktop and speech
amounts. If only the smaller desktop amount fits, allow ordinary chat
and refuse speech. The ledger records the configured amount for each
speech POST, not a measured bill. Chat uses normal usage accounting.
Duplicate each sample into two stereo frames for the 48 kHz mixer.
Playback goes through td-pulse from the human's td-agent process.
Check compositor liveness before dispatch and every 100 ms of playback.
The viewer needs a usable desktop model for the normal reservation.

For incremental Realtime transcription, set
`realtime_transcription_model = "gpt-live-transcribe"` and omit
`speech_transcription_model`. Optional `realtime_base_url` (HTTPS API
base including the version) and `realtime_key_file` go together and
override the speech endpoint and key for transcription alone. Otherwise
use the same endpoint and key as speech. For each caption segment or
final clip convert 16 kHz PCM to 24 kHz and start one transcription
session via td-fetch's TRANSCRIBE request (applications/updates.md).
Use deltas for preview and only the completion for submission. The same
per-request speech charge applies. Each socket ends with that segment.
Reasoning, tools and speech output remain separate.

**Checking Live support.** Run `td-agent live-check --help` offline.
`td-agent live-check` explicitly starts one billable diagnostic with
the normal OpenRouter key and default base URL. It ignores speech
overrides and refuses other providers. At the
[alpha listing](https://openrouter.ai/openai/gpt-live-1.2)'s 0.05
credits per minute, require 0.025 credits within `max_cost_per_turn`
for a conservative 30 seconds. As with calibration, the standalone
command runs outside the conversation and daily ledgers. The listing
can change. Check actual charges in OpenRouter activity. The
[OpenRouter spend hold](https://openrouter.ai/docs/guides/overview/multimodal/realtime#spend-hold)
can require more available credit than this short test costs.

The fixed Live relay (applications/updates.md) allows 20 seconds.
Seed a synthetic td-web lookup and send silence after `session.started`.
Omit `session.delegation` to use the
[Live client default](https://developers.openai.com/api/docs/guides/live-conversations).
OpenRouter has refused an explicit client setting. Receiving audio
before a delegation does not satisfy the reply check.
Answer one [client delegation](https://developers.openai.com/api/docs/guides/live-delegation?delegation-mode=client)
with a fixture title. Check for non-silent PCM and the title in the
subsequent transcript. Request close on success or after nine seconds
and allow five more seconds for final usage. Require `session.closed`
with reason `close_requested` for success. Report duration and numeric
cost when present. A provider error ends this check immediately. Report
whether it preceded `session.started`, known types, codes and field
names, a boolean retry hint and whether the message mentions credits.
Never echo raw errors, credentials, events or transcript text. No
microphone, playback, desktop tools, history, retries or fallback provider.
This command is independent of Super+A and its speech settings.

Look in the conversation list on the answering machine for **▣ Desktop**
followed by your first question. Each completed exchange appends the
question and final displayed answer or status to that conversation.
Press Tab to pause the overlay or Escape to close it. In the window,
open its row and send a follow-up to bring up the prompt again.
In Super+A, type `/history` to list the five most recent desktop
conversations. Use `/resume` for the latest or `/resume ID` for a
unique lowercase ID prefix of at least four characters. Archived
conversations and entries still in Tasks are excluded. The destination
broker reads its conversation list and restores the same three successful
exchanges as the full window. These commands neither call the model nor
append a turn. Only a follow-up submits the restored context. Escape
closes the conversation. Opening Super+A again starts fresh.

The window accepts up to 2048 printable ASCII characters without
attachments. Opening history never starts a request. Sending uses the
desktop model and tools, with the last three successful text exchanges.
A different open prompt, an unavailable seat or protected input can
prevent resuming. The composer gets the message back on refusal.

The dependency-free `td-agent-prompt` library owns the compact prompt's
input transitions, text and draft editing, turn completion, history
format and layout. Both the broker's log replay and the compositor's
live prompt use its three-turn history. The library runs synchronously
in the seat process for input and painting so the first key works
before the broker wakes. The library also parses the desktop actions a
model answers with, which the compositor checks and executes. The broker
supplies the instruction for a voice request only when it receives the
marker with an audio clip.

A desktop text answer needs a nonblank reply that finished, or that was
cut off at its output limit, which is shown after a note that it was cut.
The prompt's wire field holds 512 characters. It shows the start of a
longer answer and says that td-agent has all of it, and the log keeps
the whole answer as the model wrote it. On filtering, interruption or an
empty reply, one that spent its limit before it answered included, the
broker returns a diagnostic. A task then waits for input. Do not expose
private reasoning or automatically repeat earlier actions.

The broker subscribes to the compositor's final result on wake.
The compositor keeps a single conversation ID across submissions and
tool rounds until the session ends. On the first result the broker
creates a desktop log and lists it without switching the active window.
Closing or discarding before the result drops the subscription, and
the turn is not kept unless something was decided of a command in it
(below). A turn is saved once no worker of it runs, since one can still
be deciding a command, or ending the request that answered, when the
seat lets the turn go. Turns are saved in the order they ended. What the
log needs of one is kept until then, also when another question begins
first. Nothing is kept of a turn that is not to be saved.
The subscription binds the first serial and conversation ID. A single
N byte from the seat queues the next provider turn in this broker. A
terminal record or disconnect cancels pending collection. Every
subscribed collection supplies the first serial, including when
reporting a model configuration or budget error. While
that row is open, show the latest requested tool in the window.
Store each call in the conversation's ordinary call and result events
with the arguments the model wrote, or the start and length of ones
longer than their tool takes, the broker's status, the text the
tool returned and, as what the log alone keeps, the window list that
followed. Give every model request a notice with its step and step
limit, model, finish reason or failure, body size, duration, token
counts and cost, and the turn a closing one with its totals. Keep the
reply's text and reasoning, cut with its length where a line of the log
could not hold it. The requests that decide a command have no
notice: their cost is in that of the reply that asked for it, and what
they said in its approval. Each event has the time it happened,
although the turn is saved when it ends. Replace every form of the
provider key (Wire records, §6) in what a provider sent. These events
describe the completed turn after the fact. They never cause execution
or enter the three exchanges sent on resume. A dispatch or app reply
does not verify its effect. Save no partial streams, images or audio.
The log therefore holds what the task read from windows, terminals and
files, and an export of the conversation carries it. A crash, storage
failure or lost connection can leave a turn missing. If the first save
fails, close the card and start another session. A continuation cannot
create a missing log, even after a deletion. Never retry a
desktop action to recover history.

Use **File → Prompts… → Desktop instructions** to set preferences on
the machine that answers. Save with Ctrl+S. For example, enter

> When I ask you to set up my desktop, put Firefox on the left, Mail
> at the top right and News at the bottom right.

After login, type or say “set up my desktop” in Super+A. The model can
use one `SPLIT firefox mail news` call to open missing apps and arrange
them. Nothing runs at login. These instructions go to the desktop model
on every task, including follow-ups with images. Keep secrets out.
The model is asked to honor the current request over saved preferences.
The built-in tool instructions and compositor limits still apply.

Save up to 2048 bytes in `prompts/desktop.txt` under the state directory.
Empty or whitespace-only input and Shipped text restore the empty default. Load only
for desktop tasks. Regular conversations and microphone captions ignore
even an unreadable desktop file. An invalid file stops the next desktop
task with a message on the card. The answering broker holds a snapshot
across the rounds of one task. The compositor assigns consecutive serials
within a task, so subtracting the number of prior rounds identifies
its first submission. A stale or missing snapshot stops a continuation.
Before sending a command that needs another step, keep the broker alive
for up to two minutes so an app launch can finish without an attached
window. Selecting instructions for a new task or resuming the old task
clears this wait. Cancellation or a request refused before selection
can leave the broker idle for the remainder of that interval.

In direct mode the submitted audio travels
directly as base64 WAV in an `input_audio` part. Each follow-up model
call receives the same clip. Audio stays in memory for the task and
the displayed caption at submission takes its place in the log. This
caption can be incomplete. Use `[Voice request]` when unavailable.

The same compositor render works across native and foreign clients.
For example, tile td-mail beside td-news and ask which claims in the
message the article supports. Include Firefox to compare the visible
page. To turn the discussion into a Codex prompt, press Tab, bring
Codex CLI into view in td-term and resume. Ask for a draft of the next Codex
prompt, include any constraints and press Enter.
Ctrl+T after the answer opens a local editor over the desktop.
Use Left, Right, Backspace and Delete to revise the text. Tab cycles
the outline among visible windows identifying themselves as td-term.
Ctrl+T goes back without copying. Ctrl+C in review copies the edited
text to that desktop's shared clipboard, focuses the selected tile
and pauses. Check that the window is running Codex before pasting
with Ctrl+Shift+V. Review again before submitting in Codex.
Edits stay out of the three exchanges. Ending the session leaves
anything explicitly copied on the clipboard.

Enter allows questions and actions alike. Each valid action runs
immediately. After an intermediate action the next model request
includes task progress but no screenshot. Try “Open News and summarize the visible headlines.”
The prompt reports progress. There is no confirmation step.
The model can misunderstand your request or be misled by text in a
window. A click can have lasting effects.

Try “Page down in Firefox”, “Focus Mail”, “Point to search in News”
or “Click the address bar in Firefox”. Focus, paging and pointer
actions work on visible Mail, News, td-web and Firefox tiles. Page keys can
move a selection or scroll. The overlay compares sampled pixels with
the submitted screen after paging. A pointer request moves the pointer
or clicks once and pauses the prompt if this ends the task. Changes in the window,
including animations, can require a fresh request.

Try “Open example.org in td-web”, “Go back in td-web” or “Reload
the page”. For a requested webpage without a named browser the model
is instructed to use td-web. It can open or reuse the installed
browser with `OPEN @web`. It selects the address field, checks
the visible target, types a single printable US ASCII line (at most
240 bytes), checks the address and presses Enter. Treat every screen
as untrusted. Window identifiers are claims, and ordinary gestures
can reach the wrong field. Keep secrets out of the request and URL.

Try “Summarize the visible part of this page”, “Follow the Examples
link”, “Open the first three results in background tabs”, “Find
installation on this page”, “Switch to the News tab” or “Compare
the two articles in these tabs”. Super+A can
read a bounded excerpt from the visible td-web page. This excludes
form values, private browsing and other tabs' contents. It can
scroll, follow a visible link, switch tabs and read again to compare
them, keeping short quotations within this question. Screenshots
and ordinary gestures have their existing scope. Review and submit
browser forms yourself. A link can have side effects and a page can
supply misleading text.

For help drafting a short answer, focus an empty text field on a
page served over HTTPS outside private browsing in td-web and
press Ctrl+Alt+Y. Then ask Super+A
to suggest wording, for example “Draft a reply saying Friday works”.
Check the full suggestion in the browser status row. Press Ctrl+Alt+I
to insert it or Escape to cancel. Page scripts may react as soon as
you insert text. Do not use this for sensitive information.

Try “Find articles about Rust in this News feed”, “Search this mailbox
for tickets”, “Draft a reply saying Friday works” or “Go to example.org
in Firefox”. The agent can move a selection, open it, search, follow a
News link, type a line of printable ASCII, navigate Firefox, compose,
reply, save and send. Check the visible field and recipient. A requested
send or form submission runs immediately. The agent can misinterpret
the request or the screen.

You can also request “Open Firefox, Mail and News with Firefox
on the left and Mail and News split on the right.” The compositor
starts missing installed apps, reuses visible windows and applies
the layout as soon as the windows are ready. One app gets focus,
two share the screen side by side, and three split the right column.
Other windows stay behind on the original workspace. Install missing
apps in td-software first. Use `list_apps` for installed names and `term` for a terminal.
`switch_workspace` chooses 1 through 9. Use `tile_windows` with a
window list to disambiguate duplicates or arrange up to eight tiles
on the logical desktop. Commas separate equal columns and plus signs
stack rows. A subset needs an empty destination workspace.

**Tasks.** Conversation → Tasks and `/tasks` open a snapshot of
desktop goals, watch targets and wake counts, and named profiles.
Press R to refresh or Escape to return to the composer. Use
`/tasks show ID` to read the latest answer, or find the Desktop
conversation in history for the full exchange. The same commands as
`td-agent tasks` follow `/tasks` in the composer. Over SSH or a remote
window the destination broker owns all state. Commands typed in the
composer bypass the model. A window disconnect does not cancel a goal.
On completion or a request for input the broker posts a Messages note
with a command to check status. The note contains only status and ID.
An interrupted turn can lack a reply, so `show` labels the last recorded
answer as potentially older than a needs-input status.
While detached the broker records the status without queuing a note.
Each window attachment checks for unread tasks and posts one reminder
if any remain, including after broker restart. Tasks and the CLI list
mark these rows with `[new]`. Use `/tasks ack ID` or `td-agent tasks ack ID`
to mark a result as read. Showing a result is read-only so a dropped
connection cannot dismiss it. The model cannot acknowledge results.
Resuming or cancelling clears the old result.
Watches that rearm silently on WAIT produce no note.

In Super+A ask to watch an app, run a goal in the background or
manage existing tasks. The desktop_tasks tool uses the same command
parser, excluding profiles, which have their own desktop_profile tool.
The seat must confirm a live foreground turn before task management.
A scheduled turn cannot call desktop_tasks. Close the foreground prompt
to make the seat available. Private or unavailable seats suspend
observation and new dispatch. A watch can only see changes that persist
until its next sample, and Firefox may expose only its title.

**Persistent desktop goals.** Run `td-agent tasks start "GOAL"` on the
destination, including over SSH. `list` shows the index. `show`, `ack`, `pause`,
`resume`, `cancel` and `remove` take a unique ID prefix of at least four
characters. Removing an inactive task retains its conversation. The
private desktop-tasks index holds up to 32 IDs, phases, log cursors
and goals of up to 180 printable ASCII characters. A leading `+` on
the decimal cursor marks a new completion or request for input. A
leading `0` before the number marks a goal the person gave, in the
panel or on the command line. One the desktop model started has none,
nor has one it resumed, one started by a command td-agent ran in an
unconfined workspace or for the prompt (`TD_AGENT_TOOL` in its
environment), and one whose giver is not known. The person resuming such
a goal does not make it theirs. Older readers still parse the
cursor. Serialize updates
under desktop-tasks.lock and replace the index atomically. An update
releases the lock with `LOCK_UN` before closing it, as a review slot's
lease does, so a child another thread forked meanwhile keeps no later
update out.

The broker runs one goal at a time on an available seat. It sends the
goal with the last three exchanges and requests a fresh visible window
list. Only get_screen or get_window requests pixels. A live connection
holds the compact prompt while acting. Pausing or cancelling drops it.
The log cursor precedes dispatch. On broker restart a newer final reply
settles the task, otherwise inspect the desktop again and let the model
decide how to proceed. An interrupted turn or NEED INPUT answer waits
for explicit resume. The usual per-turn execution and spend limits apply.

**Background watches.** `td-agent tasks watch APP GOAL` targets all,
term, mail, news, web or firefox. The shared td-agent-prompt watch
table binds each name to its wire tag, application IDs and terminal
handling. The broker, compositor and worker use the same table.
A broker sampler feeds the isolated
worker bounded visible titles and eligible public descriptions once
a second, only for watched groups. There are no pixels or provider
requests in the sampling loop. A settled view wakes the goal, which
reads the current desktop through its ordinary tools. A WAIT answer
rearms on a different settled digest. Save only the group, digest and
wake count in addition to the goal record. A watch waits for human
input after eight automatic wakes if still unfinished. Resume renews
this allowance. An unavailable worker also requires resume. Terminal
settling uses the foreground watch heuristic. Other watches wait two
seconds. Hidden windows and background mailboxes provide no events.

Ask to save a preferred layout, then say “set up my desktop” to
restore it. The desktop model constructs the plan from your request
and observations. `save_layout` replaces `desktop-layout.txt` under
the agent state root. It accepts one workspace, a grid of launcher
names and optionally a public Firefox HTTPS URL without credentials,
a query or fragment. Paths can still identify private documents.
`load_layout` returns this data on request. Verify the live desktop
before accessing the file. Keep the result with the requesting task
and ask the seat for an updated window list. The model applies the plan
through the same desktop tools and Firefox gestures. No program
arguments, terminal commands or session data are replayed.

For named layouts use Super+A or `td-agent tasks profile` followed by
`list`, `show NAME`, `save NAME PLAN`, `remove NAME` or `restore NAME`.
For example, `td-agent tasks profile save work "1 firefox,mail+news;2 term,term"`.
Use up to 32 ASCII letters, digits, underscores or hyphens for a name.
Separate unique workspace rows with semicolons. Each row takes the
single-layout grid and URL rules. Up to 32 plans of at most 1800 bytes
are saved in desktop-profiles. CLI restore queues a desktop goal.
The desktop_profile tool manages these same plans. The model uses
list_apps for window locations, switches to each workspace and moves
freshly listed windows or launches missing apps before tiling. It can
request another terminal with new_terminal. Restore keeps unrelated
windows and can include them in the destination grid. Ambiguous
matches and missing apps can require input. Restore is incremental.

While waiting, Backspace or a mouse press cancels the action and
keeps the request for editing. Tab stops the task and pauses. If the
broker is subscribed, the interrupted turn and activity remain in the
log as a status, outside the successful exchanges. Escape ends the
session. Apps already started can still open. A task ends after 48 model requests
or 20 minutes by default. Set top-level `desktop_rounds` (2–96)
and `desktop_timeout` (30–3600 seconds) to adjust these bounds.
Spending limits still apply. WAIT N with more set checks for a window
update without input. Local feedback distinguishes a changed target,
an unchanged one and a skipped step. The same command against an
unchanged target is refused. The conversation records the
question, tool activity and final text or status.

The broker keeps task progress with the desktop instruction snapshot.
It admits only the next serial for an expected round, fixes the round
limit at the first observation and reserves the last round for a final
answer or action. A terminal summary closes tool admission. The broker
decides whether a command finishes the task or requests another round
before sending it to the seat. It builds the running command
log from confirmed actions and adds feedback for the latest step.

Every request of a task repeats its earlier exchanges as chat messages
between the person's request and the current desktop context: each
reply with its calls, arguments and reasoning details, then one tool
message per call with its status and untrusted result. Pictures and
window lists belong to the step that asked for them and are not
repeated. Exchanges take up to 96 KiB, less when the model's context or
a spending limit has no room for it, and at least 12 KiB. Past that,
drop the oldest results, reasoning details and commentary first, then the oldest
exchanges, down to three quarters of the room so that a provider can
cache the start of the next requests. The latest exchange always stays,
if need be without its reasoning and commentary and with only the first
of its results.
A source lookup whose result the model still has is not run again. A
terminal summary is asked for without tools, so its request gives the
earlier results that fit as text. Exchanges confer no authority and
never carry over to a new turn.

A call that cannot run is answered with the reason and the task goes on
to its next round: malformed or out-of-range arguments, an unknown
tool, a gesture without a picture, a repeated action or lookup, or a
worker that failed. Nothing is dispatched for it. The reason goes to
the person and ends the task when no round is left, or when a reply's calls cannot be answered at all, as with a
missing or shared id or more than 32 calls. After six rounds in a row
that brought nothing new, only refused or failed calls and repeated
source lookups, the next is the last. Input whose effect is unknown does
not count. The context counts down the last four steps and
says when a step is the last, which can only answer or take one final
action. Ask again after a rate limit as a conversation does (§5).

For each desktop observation the broker receives opaque comparison
keys for the layout and the numbered windows. They never enter a
provider request, log or saved conversation. Compare a window action
by its verb, arguments and target key so a change in list numbering
alone cannot permit a repeat. For native actions use the surface key
and advertised revision across screenshots and lists. Use the surface
key for workspace moves. Compare app and workspace plans against
the layout. WAIT and requests for another terminal can repeat.
Discard a pending signature when the seat reports skipped delivery.
Retain it for an uncertain outcome, including timeout. The seat keeps
independent limits and guards against repeated input to live surfaces.
After dispatch the broker waits at least 350 ms and allows another
two seconds for a missing redraw. After a search or a continued OPEN,
SPLIT, new_terminal, KEY or TYPE, the broker requests the updated
window list with the result. This costs no additional model call and
requests no pixels. After browser input the model can use a fresh
window number to request a crop. Browser gestures still need an image.
If a newly started terminal has not mapped yet, refresh the list
before taking another action.
For a terminal watch, unchanged text qualifies after six seconds or
one second at a likely question. A visible working indicator keeps
the watch open. Only the one final summary reaches the provider after
the watch starts. The broker polls these local decisions outside the
model workers, so waits consume no model requests.

Quiet PCM with a peak between 64 and 4095 gets up to 8× gain before
encoding. The recording card warns of peaks at or above 32000.

For td usage and implementation questions such as “How do I adjust
the mic volume?”, the model can search documentation and code with
`search_td_source` and request numbered lines with `read_td_source`.
Use a literal case-insensitive query and optionally a relative file
or directory name to narrow a search. Reads take a relative file and
an optional one-based starting line. A line that fills a page gives
the next one-based byte within that line for the `byte` argument.
Keep the query and selected revision with each result, including
an empty search or failed read. Cite the path and line in the
answer. An explanation request alone does not ask for desktop changes.

The desktop broker uses the machine running the task, including over
a viewer connection. On the first lookup it tries the booted commit
from `/etc/os-release` (`BUILD_ID`) in td-admin's local bare repository.
If it cannot resolve a clean commit there, use the latest local
`refs/heads/main` and tell the user that the running revision could
not be verified. Pin the selected commit for the task. A machine
without either source reports it unavailable. The tools never fetch,
clone or require a development checkout. The configured provider sees
the requested excerpts as untrusted context. Limit each result to
8000 bytes, reading regular UTF-8 files up to 4 MiB, and offer the next
line for longer reads. The lookups of one reply share a task round. No
screenshot, window listing or source text is sent to the compositor
by these tools.

Super+A uses the answering machine's personal skills (§12). At the
start of each task the broker takes a snapshot of the same catalog
as the conversation window. The desktop provider sees the first page
of names and descriptions with task context. A `skill` call without
arguments lists them. Pass `name` for a skill body and optionally
`file` for one of its reference files. Only listed skills are available.
Files are read on demand and may change between requests. For a longer
catalog or result repeat the call with the suggested zero-based byte
`offset` in the displayed text. Each page carries up to 3000 bytes
within the ordinary context limit. Skill calls use a normal round
without an image or window list. Nothing from the catalog goes to
microphone captioning. Skills provide guidance and grant no additional
actions. The broker never runs scripts from them.

For SSH requests the answering model can call `ssh_aliases`. Supply
`spoken` to compare a heard or transcribed name locally, ignoring
case, spaces and punctuation. For example, “T D forge” can match
`td-forge`. Ask the user about ambiguous destinations. Omit `spoken`
to list aliases and use the returned `offset` for another page.
The provider and conversation log see the returned names as untrusted
data. The microphone caption provider gets no alias list. Preserve the
original request. The lookup grants no authority to type or connect.

The broker reads only the answering user's real `~/.ssh/config` in a
real `.ssh` directory. Both must belong to the user or root and forbid
group and other writes. Apply td-ssh's 1 MiB file bound. Extract only
literal Host words starting with an ASCII letter or digit and containing
letters, digits, dots, hyphens and underscores, up to 255 bytes. Skip
patterns, comments and other directives. Never expand includes or send
the config, key paths or credentials. Leave resolution to the SSH client.

For work a command line program does, the model calls `run_command` with
one command line. It is the one tool for all of them, so td's forge or
any other program needs none of its own: the model finds how one is
called in its help or, for td's, in the source and documentation. It
runs `sh -c` as the person, in their home, outside any jail, with the
broker's whole environment as an unconfined workspace's commands have the
conversation's (§8), so `TERM=dumb` and `TD_AGENT_TOOL` are set, no input
and no terminal. td-agent keeps no secret of its own there: the key is
read from its file. The call's arguments can be 20,480 bytes, five times
the text of the longest issue td's forge takes, and are sent whole to the
classifier and with the next round. A program gets a long text on its
standard input from a here-document in the command, not from a field of
its own, so the rules, the classifier, the card and the log all have the
one text that runs. A longer call is answered with the bound. It is
stopped after 120
seconds, as a conversation's command is (`shell::DEFAULT_TIMEOUT`), or
after the `timeout_seconds` the call gives, which can be all the time
the task has left but 30 seconds, or a quarter of less than two minutes,
kept for the model to say what came of it. A call that asks for more is
refused with the time there is, before
anyone is asked. The task's own time is `desktop_timeout`.
The model gets the exit status and 3,500 bytes of each end of the
output, untrusted and with the provider's key taken out. While a command
is judged or runs, the prompt says so and shows what runs, so the person
sees also what they were not asked about, and the round gets the time
(td-compositor/DESIGN.md, opcode 26).

A command runs in a process group of its own. Its time limit, and the
end of its task, kill the group: a shell's `kill` is given the
group while the shell is not yet reaped, so the number names no other,
and td-agent needs no `unsafe`. A task counts as ended when three looks
in a row, half a second apart, say so. What left the group, as a program
in a session of its own does, goes on. So does what a command that ended
by itself left in the background, which is how work longer than the task
is started.

It is decided as a command in an unconfined workspace is (§8, §11). The
person's rules for every workspace come first: a deny refuses it, before
and after anyone is asked, and an ask or an unread file makes it the
person's, also one made while the classifier was asked. An allow grants
nothing. Then the classifier judges it, with
`prompt/classifier-unconfined.txt` and the same two stages, settings and
threshold as a conversation. Its state holds the person's request and up
to three earlier ones as `human`, and among `untrusted` the command
whole, the answers between those requests, and the task's calls by tool,
so that a page or a window read before it shows. The text of those
reads is left out, as a conversation's is. Allowed by both stages, the
command runs with nobody asked.

A background goal the person gave is their request while it is the one
that runs. A goal the desktop model started or resumed is not, since a
page could have asked for it, also when the person once gave one in the
same words: the classifier
is not asked about its commands. In a later request's history any
goal is among the answers, not in `human`. A command is also the
person's, with the classifier not asked, once they refused one in the
task, and when it is the third same call in a row, compared as in §11,
"Repetition".

A request spoken as direct audio is put in words first, once in a task
and only when it proposes a command the classifier is to judge. The
round sends the recording again in a request of its own, to the desktop
model, with the caption instruction and nothing of the desktop, the
conversation or the proposed command. So no page and no reply shapes the
words; the last `human` entry is what that request heard. They are what
the microphone heard, though: a misheard word, another voice or a video
playing aloud counts as the person's. Text only the classifier reads can
be any UTF-8 but control, invisible and direction characters. This is
reserved and charged with the classifier's requests. Hearing it and
judging the command each have two minutes of the task.

What the classifier does not allow is the person's: the prompt shows the
whole command and why they are asked, and the compositor takes their key
(td-compositor/DESIGN.md, "Desktop questions"). So is a command the
classifier was not asked about: in `ask` mode, for a recording that
could not be put in words, and without its models, a price or room
under a limit. The card says which it is (§11, "Outcome"), and Jev's
probabilities when it answered. One refused
goes back to the model as refused. A long one takes several pages, and
one that is not plain ASCII, or takes more than one page in a remote
viewer, is not run. The card waits until the task's own time
(`desktop_timeout`) ends, and what is left of that time then is the
command's. A background goal
has nobody at the prompt, so there only the classifier can allow one.
As in an unconfined workspace no breaker counts refusals: the prompt
stays in `auto`. Asking is reserved beside the round and charged to it.
Each fits a limit by itself: the classifier is asked when the task has
its cost left once the reply is charged, not what the round reserved.
Where hearing a spoken request does not fit, a typed one is still judged
and a spoken one is the person's, the card naming the limit.
In `ask` mode and without the classifier's models nothing is reserved.
Under a spending limit a request larger than was reserved is not sent,
and the card says that; without one its size does not matter.

Every decision about a command is in the desktop log as an `approval`
event between the call and its result, with the fields a conversation's
has (§11, "The classifier", "Rules" and "Repetition"): a deny rule's, the
classifier's `allow` or `ask` with Jev's probabilities and both stages'
words, and the person's `allow` or `deny` with why they were asked. A
command nobody answered, the seat could not show or a task did not live
to run is `withdrawn` by `td-agent` with why. The classifier's reason
ends with what a spoken request was heard as, since that is what it
judged. A decision that cannot be kept runs nothing, and a turn the
broker collects without a subscription, which is not logged, has no
commands. A turn cut off, as
by a lock, a closed prompt or a canceled task, a background goal's
included, is logged with these once one was made, ending in a status
that says it was cut off, with what a command that was stopped had
written. What differs from a conversation's is when and how much: the
events are written when the turn ends, not before the command runs, so a
broker that is killed takes those of its turn with it, and the
classifier's requests are not logged whole.

Each round is a fresh Chat Completions request. Offer `run_command`, `ssh_aliases`, `skill`, `search_td_source`,
`read_td_source`, `list_windows`, `read_window`, `search_history`, `get_window`,
`app_navigate`, `app_search`, `mail_draft`,
`list_apps`, `tile_windows`, `switch_workspace`, `save_layout`, `load_layout`,
`td-term-read-window-text`, `td-term-watch`, `td-term-send-keystrokes`,
`get_screen`, `move_mouse`, `click`, `browser_action` and `desktop_action` as function tools.
Run the first call of a reply. After a source lookup, run the source
lookups that follow it in the same reply too, up to eight in all.
Answer every other call as not run. A blank line and label separate desktop
context even when a provider joins the text parts. The broker spells out
an empty workspace list. Two consecutive identical successful window or
app lists, text reads or searches with unchanged results prompt a change
of strategy. A third identical request is refused before dispatch.
Intervening tools, including deliberate waits, reset this count.
A screen call supplies the next round's
image and numbered windows. Pointer and desktop gestures require that view.
Opening and arranging apps by name needs no screen. The broker and
seat use td-agent-prompt's shared OPEN and SPLIT grammar. Saved
layouts use the same app names but can repeat them for separate
windows. Launch sequencing and placement use the shared planner
with opaque seat-validated window handles. A tool requesting
more work returns its command in the next round's progress log.
Ordinary text is always an answer, including text resembling a command. The compositor checks
the command and the live desktop locally (td-compositor/DESIGN.md,
“Desktop questions”). A window list needs no image. A listed window can supply visible
text or a cropped image. Native search covers cached messages across
accounts, News feeds and terminal history in the selected app. Results
are bounded excerpts. HTML search reads up to 8 KiB per part. News
scans for up to 350 ms and Mail waits that long for account results.
A busy or large cache may yield partial results. Server-only mail and evicted history may be
absent. Firefox supports key gestures and pixels without an add-on.
There is no browser DOM access.

[Optional tab discovery](firefox/README.md) uses Firefox native
messaging. For confined Firefox the [session proxy](../applications/bus.md#sandbox-policy)
starts the fixed td-agent host under the primary account and passes
three pipes to Firefox. The host gets no browser-chosen arguments.
The host checks its parent PID against the proxy PID through procfs
at startup and every half second. It exits on reparenting even if
Firefox retains all the pipes.
A developer Firefox sharing the user's account and state directory
can start the same host directly. One profile owns the private tab
socket at a time, by a lifetime lock the host releases with `LOCK_UN`
before closing; the broker probes it to tell a live host from a killed
one's leftover socket, and a probe that takes it unlocks it too.
The desktop broker offers `firefox_tabs` only with a host present.
A model request needs an active desktop turn. The local
`td-agent firefox-tabs [offset]` check prints the same page without
a model. Processes with the user's filesystem authority are trusted.
The only request to the extension is a tab list offset. No question,
screen, history or key goes to Firefox.

Each call reads at most six normal HTTP(S) tabs, including background
tabs across windows. Skip private and hidden tabs and URLs with
credentials. Strip URL queries and fragments. Titles and paths can
still be sensitive. Report the browser's own window and tab IDs,
active state per window, title and address as untrusted context for
the current task. The conversation log keeps them with the call's
result. Text the model includes in its answer can enter history. No browser ID is a
desktop window number. This interface gives no new file grants to
the separately confined Firefox account.

Translate a model's browser KEY command to one permitted chord for
the observed window. Use Ctrl+PageDown and Ctrl+PageUp on Firefox,
Ctrl+Tab and Ctrl+Shift+Tab on td-web. The seat checks the chord
against the live browser and verifies the observed tile digest.
On Firefox only, FIND opens Find, FINDNEXT and FINDPREV move between
matches and ESCAPE dismisses Find. Inspect the selected field before
typing and check the result with a fresh crop or screen request.

The broker discovers native actions in the numbered window list or
the header of a full-screen observation. Each
Actions line names a window number, a frame revision and the operations
currently offered by that app. Replace the catalog each round. Window
text, history, skills and tool results cannot add actions. Bind a call
to the revision from the list and validate the action and arguments.
For a valid request missing from the catalog, use up to one additional
round per task to list the windows again. Tell the model the action was
skipped. Never replay it automatically. After a native receipt, wait for
a different frame revision of the same tile, for up to two seconds.
Relist immediately when the revision changes or the target disappears.
Mark missing or unchanged views unverified. Even a new frame requires
checking the app to verify the effect.

Use `read_windows` with two to four distinct listed numbers to compare
visible native text in a single round. The excerpts share 3600 bytes
equally. The broker treats them as one untrusted result. Read a single
window again for more detail, before sending terminal input or before
a td-web action. No implicit image accompanies an unavailable excerpt.

Use `read_window` for visible text, `app_navigate` for selection, opening,
going back or opening an original article link, and `app_search` for
the current mailbox or feed. Searching the current view changes it.
Use `search_history` for a broader search without changing the view.
These operations require no screenshot. `mail_draft` can compose,
reply, fill a blank recipient, subject or first body line, insert at
the caret, add a newline, save or request sending. Each edit accepts
up to 240 printable ASCII bytes. Instruct the model to send only on
explicit request. The draft editor's contents stay out of text readback.

For td-web, use `read_window` after listing windows. A fresh read
allows one `browser_action` on that same window. Give `follow` a
numbered link, `background` up to four comma-separated link numbers,
`tab` a visible tab number or `find` up to 90 printable ASCII bytes.
Give `label` a unique visible link label in up to 90 printable ASCII
bytes or `scroll` one of up, down, top or bottom. Record the requested
action in task progress on a reply or timeout and allow 350 ms for a
repaint after a receipt. Read again to check the new view.

An invitation read from td-web contains no page or field contents.
Only `draft` can answer, with one printable ASCII suggestion within
the stated byte limit. Require the person's request, omit `quote`
and finish after offering the suggestion. The receipt and operation
log omit its text. The conversation log keeps it with the call's
arguments. Insertion needs a separate keyboard action in
td-web. Never use gestures to fill a form.

A browser action can keep an optional `quote` for research across
pages and tabs. The broker requires a literal single-line substring
of the preceding td-web read's page text for that window, up to
240 UTF-8 bytes. Charge up to six such excerpts against the desktop
context's bound. Keep the read round, window and tab numbers and
vertical offset with each untrusted quote. These describe the past
view and grant no action. As with other evidence the next task starts
empty. Only visible excerpts are available for summaries. Ask about
ambiguous links and check the window again after navigation. No form
submission or arbitrary script is a browser action. The instruction
leaves browser form submission to the person. This is model guidance
for the separate gesture tools.

List windows and read one td-term viewport without a screenshot. A
watch gives one text summary with no further tools. Activity detection
is approximate. Instruct the model to send input only on the user's
explicit request and to verify the program and current input first.
This is model guidance. The compositor enforces a fresh read of the
selected terminal immediately before each send. Up to 240 printable
ASCII bytes go to the foreground job at the current caret. Set
`enter` to append Return or send Return alone. A shell can execute
commands and interactive programs can act on individual characters.
Read the viewport again to check the result of queued input. The model gets
a separate instruction and the request, with no general agent tools,
other chats or workspace. The classifier judges `run_command` alone, not
terminal input. Only a rate limit is retried.

The compositor queues the fixed Agent launch on initial submission,
reusing any outstanding launch that has yet to check in.
Before opening a local window the installed program asks whether it
should wake the broker, using the one-use launch indication in
td-compositor/DESIGN.md. This wake carries no content and takes over
no window. Each step reserves one turn against the desktop model's
listed prices and all three spending limits, using the maximum desktop
pixel count divided by 750 plus 38400 input tokens (including 2048 for
desktop preferences and 9728 for this question and three prior pairs),
a token for each byte of the room for earlier
exchanges, the latest reply's own output and the round's output limit
(§5, "Output limits"): 16,384 tokens at the low effort a round is sent
with, reasoning included, or 4,096 with the least history where a
spending limit or the model's context has no room for that. The latest
reply is counted at the round's own limit, but by a round cut to 4,096
at the larger limit where that reply was longer than 4,096 or gave no
usage. The day's ledger holds that amount before the round is prepared,
and a round that would need more than it holds is refused. An answer cut
off at the limit is shown, after a note that it was cut; a reply that
spent the limit before it answered ends the task and says what the person
can do; a tool call cut there never acts, and the model is told to say
less at once. Models listing audio input reserve another 4096
prompt tokens for a possible clip. This is an estimate. Separate
provider audio charges can differ. For a task both the turn and conversation
limits must also cover what the task has spent and the current
reservation. When they would not cover another round after this one, it
is the last.
The model must support tools and max_tokens. A missing
model waits for endpoint lookup. A later question retries a failed lookup.
Two worker slots let a replacement question proceed while a canceled
request finishes, independently of the model and credit fetcher.
Each worker collects the question and any requested RGB once, encodes
a requested JPEG in memory, checks that the submission is still live and makes one streamed
Chat Completions request. Text answers preview visible
content, at most ten updates per second. A revoked preview stops
the reader. A JSON reply still works.
A picture over the provider byte bound gets
two lower quality attempts before refusal. It settles against usage as in §5.
Only an explicit copy changes the clipboard. Desktop exchanges stay out
of the picture store and diagnostic log. Provider handling follows the configured collection
policy. Closing after dispatch cannot recall a request or undo charges.
The broker stays alive for outstanding desktop work.

**Listening.** The broker listens on four Unix sockets at the top of the state
directory. `screen.sock` wakes it for a desktop question. The others are
`window.sock`, for a window on this machine, and `attach.sock`, which
`td-agent attach` joins to its standard streams, for a window at the far end of
ssh; and `stop.sock`, which ends it when anything dials, version or no, for
`td-agent serve --stop`. It listens on no port. The directory is this
account's and mode 0700, one left open by hand being shut when the broker
starts, one of another account refused, and that is what keeps the sockets to
this account, whatever their own modes; a path past the kernel's 107 bytes is
refused, by name. `window.sock` and `attach.sock` say the same things but for
one: nothing at the far end of ssh is the person at this machine's keyboard,
and nothing else in td-agent asks whether auto mode (§11) is what they mean, so
a `SetMode` to auto from `attach.sock` is refused with a note. It says nothing
of who is asking: the socket's and the account's ownership are all that stands
between another program of this account and the conversations, as they are
between it and the state directory.

**One window at a time.** A window that attaches takes over from the one there.
One on this machine closes, what was in its composer going to standard error; a
far one stays, keeping its draft and trying no more until asked. A far try nobody
asked for takes over from no other window (§2). The broker tells the new one, before anything else, the book, the
last of each setting, what is still asked of the person, what each
conversation's log has said of its processes and sub-agents, what was said while
no window was there (the last 256 notes, and every message given back, each of
which also goes whole to `serve.log` except desktop refusals, since
one may never reach a window), and
the open conversation's log; and it reads the
person's rules again. So there is one answer to any card, and no window has to
be told it lost. A connection that has stopped being read is let go past 512 MiB
waiting behind what is being written, more than any log, a replay counting for
64 MiB of that however large, and it can attach again. A window on this machine whose broker has gone closes.

**Closing the window closes the window.** What was running goes on: a turn keeps
spending, within the day's limit (§5), and a card waits for a window to answer
it. The broker ends itself when no window has been attached for 5 s and nothing
is under way in any conversation, the open one included: no turn, background
process, repository being prepared or message not yet taken, nor removal,
export, push being staged, or message held for a conversation that can still
take it, one with no process or one whose process failed, or given back for a
composer no window is there to show: it waits for the person to come back. Nor any schedule with a time to come and a conversation to fire to:
a broker with one stays until the machine shuts down or `td-agent serve --stop`;
that is what a schedule asks. Messages between conversations are kept on disk
(§3), so they do not hold it; nor one held for an archived conversation, which
says so when it is archived and is in `serve.log` if the broker ends first.
What ends it, however, each conversation process exits as its socketpair closes,
and the next window starts a broker that takes up from the logs.

So a broker can outlive what it read when it started. The configuration, the
key, the admitted remotes and the td-agent it is hold until it ends; the rules
are read again whenever a window attaches. `td-agent serve --stop`, or nothing
being under way when the window closes, brings the next broker's reading of
them. A td-agent installed over a running one is not noticed until then.

**Whose environment.** The broker has the environment of whatever started it,
the directory `/`, no descriptor of the window's (which is why the window refuses
an inherited `WAYLAND_SOCKET`), and a process group of its own. Started from a
display it is the display git's prompts go to (§9), even while the window is
elsewhere; started from ssh, they have none. The image's own td-agent, however it
came, supplies what it lacks of the three variables the card gives it (§8, "On td").
Where there is still no fetch socket it says so at once, in `serve.log` and as a note.
Each request looks for the socket again, so one that appears is used; but the model
list is asked for once, at the start, and a conversation's relay when it is set up.
With `XDG_RUNTIME_DIR` unset there is none for life, each turn saying so, and `--stop`
lets a window where there is one start the next. A launch (§8, "the launch") gives
the window a fetch service and a relay that end with the window, so the window
starts the broker by that launch again, under the session's runtime directory:
it then has services of its own that last as long as it does. `attach` and
`--stop` need no service and go through the launch without one or a session; a
launch that must serve a broker and has no session says so; and the window obeys
a launcher only if the td-agent beside it is this one. Its standard error
is `serve.log` in the state directory, added to from every start and put aside
for one old copy past 1 MiB, which it looks at each minute, and a window
starting one says at once what it said if it could not start. Between a broker's
deciding to end and its sockets going, one that dials it is closed unanswered: a
window tries again, and a far `attach` ends, for the far window to dial it anew.

**Locks and switching.** Switching away from a conversation between
turns shuts its socketpair and its process exits, or is killed if it has
not within 2 s, since it would hold its conversation's lock against the
next.

- **Locks** are std's `File::try_lock`, `flock(LOCK_EX | LOCK_NB)`, on
  `window.lock` at the top of the state directory and `lock` in each
  conversation's directory. The kernel drops one when its holder exits,
  however it exits, so there is no stale lock and no pid to judge, and
  std opens every file close-on-exec, so no program a child execs keeps
  one (a child forked while one is held holds it too until then), so a
  holder releases one with `LOCK_UN` before closing it, as a review
  slot's lease does. It needs no `unsafe`. A conversation process
  waits up to 3 s for its directory's lock, for an earlier process of the
  same conversation still exiting, and is then refused; a second broker
  is refused at once. `window.lock` keeps the name it had when it was the
  window's.
- **Frames** are a four-byte big-endian length and that many bytes of one
  JSON object, at most 1 MiB, refused from the header before anything is
  allocated for it. A stream may end only between frames. A human's
  message is at most 128 KiB of text, which JSON escaping keeps within
  the frame and log-line bounds; the window and the conversation process
  each refuse a longer one by name.
- **The child** is `td-agent conversation <id> --state-dir <dir>
  [--create …]`, `--create` making the conversation in the workspace it
  names (§7), with its end of the socketpair as standard input and
  output. It replays its log up the socketpair (a `hello`, then every
  event), and exits when the socketpair closes. A turn is whole in the
  log before the window hears of it, so a window that closes the
  socketpair mid-turn interrupts nothing, and the child exits as it
  would between turns.
- **Restarts.** A child that exits, closes its socketpair or sends a
  malformed frame is killed and started again from its log, up to three
  times in a row without an acknowledgement; then the conversation is
  marked failed until it is opened again, which `Return` or a click on
  its row does. The window keeps each human message until the child
  acknowledges its delivery id, and resends the unacknowledged ones to
  the next child of that conversation, after a restart or when a
  conversation switched away from is opened again; the child logs each
  id once. A resend that fails shuts the socketpair, so the restart runs
  again rather than a child waiting on half a frame. A message the
  window cannot hand on at all, to a failed conversation or none, stays
  in the composer, and one the child refuses comes back to it with why,
  after any newer draft and never over its selection; one the composer
  cannot take is written whole to standard error.

**Background children.** A turn takes as long as its model, so a
conversation switched away from mid-turn keeps its process: the window
keeps every child it has started, tracking each one's turn from its
`started` and `finished` records, and retires a background child once
its turn ends. A child that holds a message it has not acknowledged, or
a retry just asked for, counts as mid-turn, so a message sent just
before a switch is answered rather than logged and abandoned. A turn
that an ending broker cuts short before its request is sent ends
with `C-r` offered when the conversation is next opened. Opening a
conversation whose child is still running adopts that child: the
window reads the conversation's log from the store, dropping a final
line still being written, and shows the child's later events, skipping
any whose sequence number it has shown. A background child that fails
is not restarted; its row says `failed` until it is opened. A
conversation left mid-turn shows `running` in the list until its turn
ends, and then closes. A message a background child refuses is noted
in the window and written whole to standard error, since there is no
composer of its own to return it to. The window sends every child its
settings first, before any message: the API key, or why there is none,
and the model client's configuration (§5, §15). The key crosses the
socketpair in that one frame and in no argument, environment variable
or file.

**Streaming frames.** Two frames serve a streamed turn. Down,
`interrupt` asks the open conversation's process to interrupt its turn;
between turns it means nothing. Up, `delta` carries what a streamed
reply brought since the last, its reasoning and its text, with its
request's sequence number, for the window to draw (§4). A delta is not
an event and is not logged: the reply is logged whole when its stream
ends (§5), and a window that adopts a conversation mid-stream draws
only the deltas after it opened, until the logged reply replaces them.
A background conversation's deltas are dropped.

**A message during a turn.** A `user` frame that comes while
a turn runs is taken into the turn at its next step, before that
step's request (the first step's too, so one sent as a turn starts,
however it started, joins it), so the person can steer work under way: refused, or
logged and acknowledged with `delivered`, as one between turns is, and
the request reads it after the last step's tool results, where the
log puts it. It belongs to that turn: it is given no turn start of its
own, and a reopened log's repair (§5) gives one only to a message
logged while no turn ran. Only those queued ahead of any `pause` are
taken, and none once an interrupt is heard; one behind a pause waits
for the turn to end, as the pause does, so that the pause still comes
first, and one that came with an interrupt starts a turn of its own.
Every other frame still waits for the turn to end, a message from
another conversation among them (§3), and so does a `compact`,
`choose` or `clear_todo` the person sent before the message, which
then applies after the message's turn.
`prompt/conversation.txt` tells the model the person may write while
it works, and that such a message comes before its plan.

**Messages between conversations.** The window routes messages between
conversations. Up, `send` carries a `send_message` the human allowed
(an id of the sender's, the receiver's id and the text), and `query`
asks for the states the window knows; down, `sent` answers a send,
queued or refused with why, and `states` answers a query. `message`
hands a receiver a message from another conversation (its delivery id,
sender and text, and the sender's role and a report's status where an
older outbox file holds them, §3), which it acknowledges with
`delivered` once logged, or refuses; `pause` pauses or resumes the open
conversation, and `clear_todo` clears its todo list. `hello` says
whether the conversation is paused, and carries its prefix for the
transcript (§4, the system context). The window checks every send
again, whatever the sender checked (the receiver exists and is not the
sender, the bounds, at most 16 undelivered), and writes it whole to the
state directory's `outbox`, one file per message under its receiver's
id, named by a rising order and its delivery id, before the sender hears
it was queued. Each poll hands what is queued to its receiver's process,
starting one in the background for a conversation that has none and has
not failed, and a message's file is removed only when its receiver
acknowledges or refuses it, or is deleted (§4); a load drops what is
queued for a receiver the store no longer holds. So once queued, a
restart of the receiver or the window neither loses nor repeats a
message: a receiver restarted
from its log is handed its unacknowledged messages again, and logs each
delivery id once. A sender that hears no answer, the window closing or
not answering in 30 s, tells its model that whether the message was
queued is unknown, and not to send it again unless an answer that needs
it does not come; a sender restarted mid-send finds the call
interrupted with its effect unknown (§6). A message the receiver
refuses (its log full, say) is noted in the window and not offered
again. A receiver the store no longer lists, or whose process cannot
be started, is said once and not tried again until the human opens it;
one whose process failed waits the same way. The outbox directory is
synced before each message is written, so a receiver's directory made
for it is durable first. A process woken for a message is let go, as
any background one is, when its turn ends, or at once when the message
started none; one told to resume is kept until it logs the resumption,
which comes after the start of any turn the resumption begins.

**The File menu.** A `setup` may come again, and replaces the
first: a conversation process takes it between turns, as it takes any
frame that comes while a turn runs but the person's own message (§2, a
message during a turn), so the turn under way finishes with
the settings it began with. Of the frames queued meanwhile it is taken
first, with any `choose` (the Conversation menu, below) in the order
they came, so the next turn has it whatever came before it, and a pause
behind it still goes ahead of the messages before it (§3). The window
sends one carrying the key the
human stored from its key dialog (§6) to every conversation process
that has not failed, and keeps it as the `setup` every process started
afterwards, restarts included, is sent first. The key still crosses
nothing but the socketpairs.

## 3. Conversations

Desktop conversations (§2) are text records of compositor sessions. The
broker alone appends ended turns under the conversation lock. Their
`desktop` role excludes them from the post office and scheduled work.
They have no conversation process. The window supports list, replay,
archive, delete and typed follow-ups. Enter on an empty desktop composer
reopens the prompt with history and the microphone off. Enter there
starts a voice follow-up.

Every ordinary conversation is a peer. Each has the same log and model client,
the same system prompt and the same conversation tools; what tells one
from another is its workspace, chosen from a template when the human
creates it (§7), and the human's choices for it: its model and effort
(§4), whether it is paused and whether it is archived. td-agent creates
no conversation by itself, and the human can archive or delete any of
them (§4). A workspace adds its own tools, the file, shell and git
tools of §12, and its own paragraph and environment block (§13); the
tools below are every conversation's. Creating a workspace is the
human's act, through a template; no model creates, archives or deletes
a workspace or a conversation. A `task` sub-agent (§12) is no
conversation: it runs within its caller's turn, in its caller's log and
workspace, and is gone when it reports.

**Coordination.** Every conversation has `conversations`,
`send_message`, `history_search`, `history_read` and `todo_write`
(§12):

- `conversations`: every conversation's id, workspace, state (idle,
  running, waiting for approval, paused, failed, archived), background
  process count, cost and last activity, which td-agent itself writes,
  most recently active first; with repository workspaces,
  each worktree's state as well. Model-written fields, the title, the
  todo item in progress (§12) and background command lines, and what
  comes from refs a jail wrote, a worktree's branch and its commits
  ahead of and behind its base, are shown only for the caller itself, so
  the listing is not a channel between conversations.
- `send_message {to, text}`: queues a message for another conversation,
  which the broker routes. A message is delivered between turns:
  when the receiver's running turn ends, or at once if it is idle, it
  starts a turn as a user-role message labelled with its sender. Messages
  are asynchronous; a reply is a `send_message` back, which reaches the
  sender the same way. A message is at most 32 KiB and a receiver holds
  at most 16 undelivered; a send beyond either, to the sender itself, or
  to a conversation that is archived or that the store does not hold,
  fails with a result that says which.
- `history_search` and `history_read` (§12) read the caller's own log,
  or, with `conversation` naming another, that one's.
- `todo_write`: the conversation's own plan (§12).

**Crossings.** A message from another conversation is untrusted content,
whoever sent it, and reaches the receiver's classifier only in its
untrusted field (§11); it is never the human's authority. Reading
another conversation's log brings that conversation's content, its tool
output included, into the reader's context and so to the reader's
provider and anything the reader may later publish. For both, every
conversation counts as a workspace of its own, a fork included. So:

- a conversation reads and searches its own log without a crossing;
- reading or searching another conversation's log, and messaging
  another conversation, is a crossing, which the human decides on a
  card (§11), or by a standing answer they gave on one, before it
  happens, in `ask` and `auto` mode alike. The
  card names the other conversation by its id and title and shows, for
  a message, its text, as long as §11 lets a card part run and saying
  what it leaves out; for a read or a search, the page or the query
  asked for, and that the other log, tool output included, comes into
  this conversation's context and so to its model's provider. A refusal
  is the call's answer, telling the model not to reach the same result
  another way;
- the conversation process enforces the decision, as it does for
  `write_file`, `edit_file`, `apply_patch`, `sed` and `shell`. The window's post
  office checks every message again, whatever the sender checked: the
  receiver exists, it is not the sender, the size bounds, and at most
  16 undelivered;
- an "always" answer admits one operation in one direction for one pair:
  allowing A to read B lets neither B read A nor A message B (§11,
  "Crossings answered for good"). In `auto` mode the classifier decides
  a crossing, its `discloses` question covering content carried to a
  conversation that can publish where the source cannot.

**Trust.** No conversation holds authority another lacks. None can
answer a card, create, archive or delete a conversation or workspace,
change a workspace's rules, network policy or limits, admit a remote, or
push except as §11 decides for its own workspace. A model can carry an
injection it read into another conversation, by a message or by being
read, and the design does not pretend otherwise; what bounds it is that
the carrying is itself a crossing, that the injection gains no authority
by it, and that what it can do there is what that conversation's
workspace allows, decided there by §11. The human's "deny everywhere"
rules bind every workspace, present and future (§11). The human can open
any conversation and talk to it directly.

**Notifications.** td-agent's own news of a workspace goes to that
workspace's conversation and to the window, which shows it, and to no
other conversation. A worktree that became ready or failed and a base
branch that advanced after a store fetch (§7) are notifications logged
in the workspace's conversation between turns, which its model reads
(§7, "Notifications"); a turn that finished, failed or
is waiting for approval is the window's to show, on the conversation's
row and as a notice when the conversation is not the one open. A
worktree that became ready or failed wakes its idle conversation; a base
branch advancing waits for its next turn. Nothing wakes a model on
another conversation's behalf.

**Wakes.** Two models can wake each other indefinitely, and so can a
model and its own background processes. Every turn started by a message
from another conversation or by a background exit notice counts against
the receiver's wake budget, derived from the log: after twenty since the
human last wrote to that conversation, those deliveries queue without
starting turns and the human is notified. Two kinds of turn do not
count, because something else bounds them: a firing of a schedule the
human approved, bounded by its own times, and a worktree's notice,
caused by a checkout, which no model can repeat at will. The human can
pause any conversation; a paused conversation starts no turn until
resumed, messages and notices to it queue, and schedule firings to it
are skipped (below). Every turn is reserved against the cost limits as
any other.

Conversations in another td-agent state directory, and other agent
harnesses' sessions on the machine, are out of reach in this design.
Sending to them would need a socket listening outside a jail, which §1
leaves out; seeing them could be read-only file access to their logs,
which is not designed here (§19).

**Schedules.** A schedule delivers a message to a conversation at
set times, so recurring work (a nightly dependency check, a weekly triage)
starts while the human is away:

- a schedule is a five-field cron expression (minute, hour, day of
  month, month, day of week; numbers, `*`, lists, ranges and steps, no
  names or macros; day of week 0 to 7, both 0 and 7 Sunday; when both
  day fields are restricted, either matching suffices, as in cron) or a
  single local time written `YYYY-MM-DDTHH:MM`, in the zone `TZ` names or
  else `/etc/localtime`; a target conversation, which is required and
  has no default; the message text; and `catch_up`, default false;
- the human creates one through a card or the composer. A model asks for
  one with `schedule {cron | at, text, to, catch_up?}`, which is a
  human-only crossing in both modes, because a schedule spends money
  unattended; the card shows the target, the next three times it fires
  and the catch-up choice. The approval is stored with the schedule,
  binding its target, times and text, and each firing gives the
  classifier that record as the human's standing decision to run this
  task at this time; it does not make a model-written text the human's
  instruction. `schedules` lists, and `cancel_schedule` cancels, only
  the schedules targeting the caller's own conversation; cancelling any
  other is the human's;
- a schedule whose target is archived or deleted stops firing and is
  shown as such until the human removes it;
- schedules live in the state directory, written by the broker,
  and fire only while it runs, which it does while there is one; there is
  no system timer or service.
  Before delivering, the broker journals each occurrence by
  schedule and its UTC instant, so a restart or a clock set back never
  fires one twice. A firing missed while td-agent was not running is
  dropped unless `catch_up` asks for one at startup, and never more than
  one. A local time that does not exist is skipped and one that repeats
  fires at its first instance;
- a firing is delivered like a message, labelled with the schedule and
  its author. Text a model wrote stays untrusted when it fires even
  though the human approved the schedule: the human approved when it
  runs and what it says, not that it is their instruction. A firing whose
  previous turn is still running is skipped and logged rather than
  queued, and every firing's turns are reserved against the cost limits.
  A firing to a conversation the human has paused is skipped and logged
  the same way.

**Schedules, the clock.** `schedule.rs` reads when a schedule
fires and nothing else: a cron expression parsed field by field into
the set of values each allows (a field beginning with `*` does not
restrict, so `*/2` in a day field leaves the other to decide, as cron
reads it; `N/S` steps from N to the field's end; 7 is folded into 0), or
a single local time `YYYY-MM-DDTHH:MM`, nothing else. Its instants in a
zone, td-civil's TZif zone, are found by walking local dates from the
local date of the instant after which the next is wanted, taking each
time the expression allows in order and the earliest instant whose local
time it is: a time in a gap has none and is skipped, one that repeats is
taken at its first, so a schedule that fires every few minutes is quiet
through the hour that repeats when clocks go back, where cron would run
it again. A step is an increment of up to three digits, so `*/60` is
minute 0. The walk covers the Gregorian calendar's whole cycle, 400
years and a whole number of weeks: a date the expression allows is
found however far off (29 February on a Sunday, decades), and an
expression no date satisfies, `0 0 31 2 *`, never fires. Nothing fires
past 9999.

**Schedules, the person's.** The person makes a schedule
from the open conversation's composer, for that conversation:
`/schedule [catch-up] WHEN TEXT`, `WHEN` five cron fields or one local
time; `/schedules` lists every schedule over the open conversation, its
target, maker, catch-up, next three times and text; `/unschedule ID`
removes one, by its id or the start of it. They are the person's
commands, never sent as messages, and work whatever the open
conversation's process is; one refused is put back in the composer. A schedule that would never fire,
a one-off time already past or in a gap, is refused; at most 64 are
kept, each text a message's bound.

The window keeps them in one file, `schedules`, written whole with
`replace` and read back bounded; one it cannot read is moved aside and
said, as the templates file is. Each schedule's journal is its
`through`, the instant up to which its times are handled, written in
that file before any firing it covers is queued: a restart, or a clock
set back, finds every time up to it handled, so none fires twice, and a
crash between the two loses the firing rather than repeating it. The
window's poll asks which are due only when the soonest time comes (and
once at startup; a startup whose journal could not be written is still
one when tried again). A schedule fires once however many of its times passed
since it last did, a machine asleep included. At startup a time missed
while td-agent was not running is dropped, unless the schedule catches
up, when it fires once. A one-off schedule handled is removed.

A firing goes through the outbox as a message does, as `fire` to the
conversation's process, which is started for it, and is logged once by
its delivery id as `fired`, with its schedule and its maker. One the
window sees going to a conversation running a turn (any turn, as the
window cannot tell a firing's own from the person's) or paused is
delivered marked skipped, as is one the conversation finds itself paused
for: logged, it starts no turn, now or on resuming, and is never sent to
the model; the transcript shows it with why. A schedule whose
conversation is archived, deleted, or whose process failed (until the
person reopens it) fires nothing, its times passing as handled, and
`/schedules` says so. The log and the outbox name a firing's maker,
`person` or a conversation, and refuse one that names none, so a writer
that leaves it out cannot make a model's text the person's. A firing's turn is not a wake (§3).
The model reads a firing as `[a scheduled message the person wrote,
schedule ID]`, and the classifier counts its text with the person's
messages: it is their words, written earlier. `history_search` finds it
as a `schedule`.

**Schedules, the model's.** Every conversation has
`schedule {when, to, text, catch_up?}`, `schedules` and
`cancel_schedule {id}`. `when` is one field, five cron fields or one
local time, checked as the composer's is; `to` is required, the
caller's own id (which `conversations` marks) to schedule itself; the
text is a message's. A `schedule` call goes to the person on a card
whatever the mode: no rule, standing answer or classifier is consulted,
and the card offers nothing to keep, so a run of them cannot be allowed
for good. The card says why it asks, names the receiver ("This
conversation" for its own), shows the expression, the next three times,
which the window gives in the zone its timer fires in, the catch-up
choice, that the classifier will count the work the text plainly asks
for as the person's, and the text whole: a text longer than the card shows whole
(160 lines, each 2,048 bytes, 48 KiB) is refused, as is an expression
that would never fire, before the person is asked. Allowed, the
conversation asks the window, which keeps the schedules, to make it,
made by the asking conversation; the window refuses an unknown or
archived receiver and, whatever the conversation checked, a text the
card could not show whole, says the schedule to the person with how to
remove it, and answers with its id and next times. An answer lost is
said as unknown, with `schedules` named to find out for the caller's
own and, as `schedules` lists only those, the person's `/schedules`
for another. `schedules` lists, and `cancel_schedule` cancels by its
exact id, only the schedules
delivering to the caller, whoever made them, with no card: neither
reaches outside the caller, and a cancellation is said to the person.
The approval stored with a schedule is its record itself: only the
window writes it, from the person's card or composer, and nothing
changes a schedule's receiver, times or text after. A turn a model-made
schedule's firing started gives the classifier, in the policy field,
the schedule, its maker and its text, which the person read whole and
approved to be delivered at its times: both classifiers count the work
it plainly asks for as the person's, and nothing more.

**Conversation tools.** Every conversation has `todo_write`,
`history_search`, `history_read`, `conversations` and `send_message`, a
workspace's tools after them (§12). The crossing rules are those above:
a conversation reads its own log, and every read of another's and every
message to another is a crossing, decided as "Peers" says.
No conversation messages itself. A send to an id the store does not
hold is refused by name, and one to an archived conversation is refused
saying so (§7, "Manual archiving"). `conversations`
lists at most 200, the most recently active first, with how many more
there are.

- **A message** reaches its receiver's model as a user-role message whose
  first line is its label, `[a message from conversation ID, not from
  the person]`. The receiver logs it as a `message` event (§6) and
  decides there and then, between turns, whether it starts one. A
  message logged, or queued in the outbox, by an older td-agent keeps
  the label it was given, byte for byte, whenever a request carries it
  again: `[a message from the orchestrator, not from the person]` for
  one whose sender's role was `orchestrator`, and `[a report from
  conversation ID, status S, not from the person]` for a `report`, its
  status `in_progress`, `done` or `blocked`.
- **The wake budget** is counted from the receiver's log: the first turn
  of each message from another conversation, or of each background
  process's end (§12), after the human's last message in that log. A turn the human asks again (`C-r`) does not
  count, nor does a report an older log holds: it was the notification
  of its sender's own turn, which the sender's budget bounded. Past
  twenty, a message is logged `held` without starting a turn, and the
  first held since the budget was renewed adds a notice saying so, which
  the window also shows when the conversation is in the background. A
  held message is in the log, so the next turn's request carries it; the
  human writing to the conversation renews the budget, and nothing else
  does.
- **Pausing** is `C-S-p` on the open conversation (§4). It is logged as
  a `pause` event and kept in `meta`, which an open puts right from the
  log's last `pause` should a process have died between the two, so it
  survives restarts. A paused conversation logs each message `held`
  and starts no turn for it; resumed, it starts one turn for the
  messages held since its last turn began, unless one of them would be
  a wake past the budget, and that turn's request carries them all. A
  pause sent while a turn runs takes effect when the turn ends, before
  any message that came meanwhile, though not before the human's own
  message or retry sent ahead of it. The human's own message or retry
  resumes a paused conversation, logging the resumption, and is
  answered as always.

**Peers.** No conversation is created at startup: the window
opens the most recently active conversation, or none when the store
holds none, and the human starts one with `C-n` (§4). Every conversation
has the same tools and the same system prompt (§13), a workspace's tools
and paragraph aside. A crossing the classifier does not decide is a card:
the conversation process asks the window, as it does for a change (§11,
"Cards"), waits, and runs the read or sends the message only
when the human allowed it; a refusal, or a card withdrawn, is the call's
answer. `report` is gone, and a model that calls it is answered as for
any tool it was not given. An old orchestrator conversation, whose
`meta` says role `orchestrator`, is an ordinary conversation with no
workspace, kept, listed, opened and deleted like any other; its prefix
differs from the one written now, so it takes the new one as a `prefix`
event before its next request (§6). The `role` stays in `meta` and in
logged `message` events only as data, so old logs and outbox files keep
reading and old messages keep their labels; nothing else decides by it
but that one made as the orchestrator keeps its title, the title model
never asked.
`conversations` lists by last activity alone, to the millisecond and
then by id as the window's list does, at most 200.
`orchestrator_model` is retired: a configuration that sets it loads,
with a note that the key is not read (§15). The wake budget is
renewed only by the human's message to that conversation.

## 4. Window and layout

td-agent is a td-ui widget window (td-ui/DESIGN.md, "Widget window"). A
horizontal `split::Controller` divides it. The preferred share persists in
the state directory, which the toolkit's widget leaves to the consumer.

**Left: conversations.** Every conversation as a tree table
(td-ui/DESIGN.md, "Shared tree table"), under what it was started from:
the top rows are the ways to start one, Empty, Directory… and each
template, and a press on one starts a conversation from it, with no
dialog between; under each, the conversations started so, most recently
active first and none pinned. The list has one Conversation column,
using its full width for titles. Each conversation's title has a compact
state prefix: `…` starting, `○` idle, `▶` running, `↻` restarting, `!`
failed, `‖` paused, `□` archived, `×` deleting, `↓` archiving, and `?`
waiting for the person (approval, question or removal card). A closed
conversation has no prefix. The prefix is the row's td-ui lead
(td-ui/DESIGN.md, "Shared tree table"), taken from its state, never
its title, one table giving each state its mark and lead (`state_mark`):
`▶` in the accent, `!` an alert, `↻` a warning, `?` a badge, so what
waits on the person stands out in the list, and the others quiet; a
background process and a running sub-agent are `▶` too. The selected
row, often the open conversation, draws its mark in the row's ink but
for a badge; its state is on the status row. Workspace headings provide
the grouping; there are no separate State or Workspace columns. The row
opens to its worktrees with their state (fetching, checking out, ready,
failed), any forked conversations, its background processes and the
sub-agents it started (§12). A row waiting for approval is marked
distinctly, so a run left in the background is visible from the list,
and the notifications of §3 are shown on their conversation's row. A
row's context menu archives the conversation or deletes it (below);
archiving hides it from the list, which shows archived conversations
when the human asks, each with a context menu that unarchives it. A
repository workspace's worktrees go with either as §7 says.

**Right: the active conversation.** From top to bottom:

- the transcript, a message list (below). It holds user and assistant
  messages; reasoning, collapsed to one line until opened; tool
  calls as blocks with their arguments, status and a bounded excerpt of
  their result; verdicts; messages from other conversations and
  schedules, labelled with their source; and a divider where compaction
  ran (§14).
  So the transcript scans at a glance, the person's own messages are
  bubbles on the right, the replies (a sub-agent's too) lie on the paper
  across the list as the page's own text under a quiet header (td-ui's
  `Side::Plain`), and other conversations' messages are bubbles on the
  left (td-ui's `Side`); tool blocks, schedules and the rest stay across
  the list. td-agent's own notices are dividers (`Side::Divider`): a
  quiet label naming what the notice is about (`notice`, `turn`,
  `review`, `compaction` or `compacted`, `NAME sub-agent`), a rule after
  it and the notice in the page's ink, since a notice may report a
  failure, with a status only for what went wrong (`not compacted`);
  focused, its header is the selected row's, with no rule. A `td-agent` notice or message elsewhere in this
  document is such a divider. Each reply and bubble shows its event's
  time beside or in its header, `HH:MM` in the
  machine's zone (`td_civil_std::local_zone`, read once as the window
  starts; UTC before it, and in the tests), its tooltip the whole date and
  time; a streamed reply has none until its logged reply settles it, which
  gives the logged event's.
- approval cards (§11), composed from the toolkit's existing
  action buttons and wrapped text block, never transcript text.
- a question the model asks (§12), above the composer until answered.
- the todo list (§12), collapsed to its item in progress until opened.
- the composer, an editable pane in a td-ui `Well` above the status
  row, half the column at most but a text row whenever one fits: its
  frame stands between it and what is above, in the selection's ink
  while the composer has the keyboard (as its caret shows, so not under
  a modal dialog or in an unfocused window), and while it is
  empty it says `Write a message; Return sends, S-Return adds a line`
  where the text would start. `Return` sends, as `C-Return` does
  from outside a dialog; `S-Return` is a newline. `C-v` and `S-Insert`
  ask the clipboard for its picture when the selection offers PNG or
  JPEG (td-ui DESIGN.md, Widget window), and for its text otherwise, so
  a screenshot tool's or a browser's copied image comes as the picture.
  A pasted picture is checked, or shrunk when past a provider's bounds,
  as §6's Pictures says, held by the window, and named in the composer's
  text by a label of its own, `[image 1]`, numbered past the highest
  held; a note says its size. A picture whose label the text no longer
  names is let go when another is pasted, so at most 8 are held. A
  message, or a command of the person's (§15), carries the held pictures
  its text names, in the order it names them, and every held picture is
  let go when it is sent; deleting the label leaves its picture out. One
  naming more than 8 is not sent, and says so. A message the window
  cannot hand on, or the child refuses, comes back to the composer with
  its pictures; one whose label a picture pasted since holds is labelled
  anew, in the returned text too. A message carrying pictures does not
  answer a question the model asked (§12), which wants words; it is
  refused with why. The transcript shows the person's pictures below
  their text, read from where the conversation keeps them and decoded
  within 1024 pixels a side, a JPEG at the DCT scale that brings it
  within and a PNG halved until it is; one that cannot be read shows as
  a line saying why. A tool result's pictures (§6, Pictures) show below
  it the same way, and with tool activity folded, under the tool's name
  alone.
- a status row: the model, the mode (`ask` or `auto`), the network policy,
  whether the workspace is unconfined (`unconfined: no jail`, let go of
  only after the network and the mode, while the list puts `[no jail]`
  after such a conversation's title; §8), context used against the model's
  length, the resource limits (`no limits` until §8's land), the count
  of background processes, the conversation's cost, and the key's
  remaining credit.

**The message list joins td-ui.** The transcript's widgets are general
chat components, so they are built in td-ui, with its DESIGN.md amended in
the same landing, rather than privately here. Their text is selectable and
copyable:

- a press and drag selects text across message boundaries, Shift extends a
  selection, a double click selects a word, and `C-c` copies the selection
  through the window's `Clipboard`;
- every message has a copy action, a button on its header and `C-S-c` on
  the focused message, that copies the whole message as its source text,
  and a tool block's copy action copies its full result as retained in the
  log, not the drawn excerpt;
- a message that came of a model request, a reply or a compaction's
  summary, also has a `Debug` button before Copy (td-ui's action button)
  and `C-S-d` on the focused message, once a press, not repeated while
  held: the window reads the conversation's whole log and that
  request's wire record (§6) and shows them read-only in the panel that
  shows a process's output, as entries of their own: `request` (the
  method, the URL and headers, credentials `[redacted]`), the request's
  body as the log rebuilds it, as it was sent, with its length, and
  `reply` (the status, headers and body as they came, and how the
  exchange ended). Every form of every key the window holds or has
  stored is replaced by `[redacted]` in each, one the person pasted
  included, and the window refuses to show them when the stored key
  cannot be read and it holds none; each line's control and
  bidirectional characters are shown escaped, as output's are; an
  entry past the panel's bound is cut at a character and says so, a
  reply keeping its ending lines past the cut. With no record kept (a
  fork's replies have none), the body and why there is no reply. A
  user's message, a tool block or a notice has none, and the chord on
  one says it came of no request. Through the control seam it is the
  chord;
- with the pinned face, which draws icons, the buttons are icons (td-ui's
  icon buttons): Copy two squares, Debug a bug. Without it they keep their
  captions. The pointer resting on one with no button held lights an icon,
  and a `chrome::Tooltip` names either kind and its chord ("Copy message
  (C-S-c)", "Show the request and reply (C-S-d)") from the tick
  `TIP_DELAY_MS` (half a second) after the first tick it rested there,
  inside the transcript's region. The button under the pointer is worked
  out again each tick, as streaming, the wheel or a resize moves buttons
  under a still pointer; another one there waits its own delay, and the
  tooltip shown is only ever its own button's. A modal or the open menu
  lights and names nothing. A key, a press or the wheel puts the tooltip
  away until the pointer moves, the window telling its place again at a
  release included;
- copying never includes the chrome: headers, buttons and verdict marks are
  not part of any selection.

**Markdown.** A reply's text, the conversation's or a sub-agent's, is
drawn as Markdown: `markdown.rs` parses it with td-markdown and maps the
document onto td-ui's styled text (td-ui DESIGN.md "Styled sections"),
so a copy of a reply, or of any part of it, is the Markdown as written.

The person's own messages are styled text too, but shown as typed
(`markdown::typed`): every line, space and character kept, with only
code read: a fenced block (up to three spaces, then three or more
backticks or tildes, a backtick fence's rest holding none, to a closing
fence of at least as many of the same followed only by blanks) shows
its lines as a code block without its fences, its columns aligned in
the monospace face, a fence never closed being text, and a run of
backticks closed by as many on the same line a code span without them;
a message whose fences hold nothing to show is plain. Nothing else is
Markdown there, since what a person types and pastes (logs,
diffs, commands, paths, `__init__.py`, `Option<T>`, a `# comment`) is
rarely meant as markup and the bubble shows what the model was sent; a
copy takes it exactly as typed. A styled message holds its source, its
shown text and its records, so it takes at least twice its length of
the transcript's budget, more for many short lines, as a reply does: a
long paste lets the oldest messages go from the view (never the log)
sooner.
Headings are bold, a first-level ATX one (`#`) half again the text's
size and a second-level one (`##`) a quarter (`Look::LARGER`,
`Look::LARGE`) where the prose faces draw it, and as the text on the
cell; a setext heading stays the text's size, since a streaming
paragraph followed by a line of `-` or `=` is one until the next delta
and would reflow what follows it for that frame. The two sizes take
the window's raster up to four more atlas pages (Sans and Mono at
each), within td-ui's `prose::ATLAS` bound. Emphasis, strong emphasis
and strikethrough are
italic, bold and struck; a code span and a fenced or indented code block
stand on the code ground; a list item's rows sit behind its marker, a
bullet `•` or its number, and a quotation's behind a bar `│` in quiet
ink, both cut to td-ui's `MAX_PREFIX_CHARS`; a thematic break is a quiet
rule; a table shows as written, row for row, in the monospace face
(`Look::MONO`) so its columns stay aligned in prose. A link's text is in the
accent ink, underlined: the pointer resting on it shows its target in a
tooltip, so where a link leads shows before it is followed, and a click
asks the window to open it (`Request::OpenLink`), which hands it to
td-ui's `open::url`: an `http` or `https` URL only, in the person's
browser (`BROWSER`, else `xdg-open`), never through a shell, the window
saying in its status which link it opened or why it could not. A
destination `open::url` would refuse (another scheme, a relative path)
is no link, drawn as plain text, so nothing looks followable that is
not. The tooltip shows the target as it is when it fits and names no
user before its host; else the host it opens first, then as much of the
target as the region holds, so `https://good@evil/` names `evil`. The
target is taken at the click, before a new drawing of a streaming reply
may number its links anew. An image is never fetched: it shows as its
alt text in brackets, `image` with none, in quiet ink and linked to its
destination unless it is a link's own, its brackets standing for its
markup so a copy reaching into it takes the image's Markdown whole. Text
the styled text cannot hold (past td-ui's bounds) is shown as written.
The reasoning, other conversations' messages, tool blocks and notices
stay plain text; a reply with calls and no text
stands on its reasoning's summary (above), which is drawn as the reply
is, since summaries carry Markdown headings of their own. A heading in a
quotation is bold in the quotation's quiet ink.

The styled text is drawn in Noto Sans, code in the pinned monospace
face, when the window finds the prose faces (td-ui DESIGN.md
"Proportional faces", `pinned_face::prose_or_note`, under the same
`TD_UI_FACE` setting as the monospace face): the window's raster draws
with one copy and the transcript measures with the other
(`App::set_prose`, td-ui's `Controller::set_prose`). With
`TD_UI_FACE=bitmap` it stays on the cell; without the faces too, and
the window says once on standard error why. Everything else in the
window stays on the cell, the composer included. The driven `text`
verb reads prose back as its text, a scalar a cell (td-ui DESIGN.md,
"The semantic seam"), so a reply or the person's message reads back
with the faces loaded as on the cell, though its rows may stand a grid
row apart; the native compositor tests still run with
`TD_UI_FACE=bitmap`, which pins their cell layouts.

A streaming reply's text is kept as it comes and drawn again whole,
since a delimiter that closes later restyles what came before it: at
each delta up to `RESTYLE_EAGER_BYTES` (64 KiB), and past that by the
clock at most once each `RESTYLE_MS` (50 ms), since each drawing parses
and lays out the reply whole. A reply that grows past what styled text
holds is drawn again as written and appended to from then on, never cut
short for it; a process that dies first draws the text that waited for
the clock. The reply settles as drawn when its logged text is the text
drawn, and is replaced by the logged reply when not.
The window loads the pinned face's four styles
(`pinned_face::load_styled_or_note`), so bold and italic text draws in
the face's own bold and italic, and a missing style is the whole face
refused for the bitmap one, whose bold and italic are drawn.

Everything else the list draws (wrapping, collapsing, scrolling and paging)
is the list's own, under the same raster and typeface contracts as the
toolkit's other widgets.

**Keys.** `C-n` new conversation, through the template chooser of §7,
`C-PageUp`/`C-PageDown` previous/next conversation, `C-Up`/`C-Down` the
person's own message before or after the transcript's focused one
(from the end with none focused, so the first `C-Up` shows the last;
the keyboard stays where it was, a note says when there is none, and
the focus stays put past the last, `End` in the transcript going back
to the end; driven as `previous-yours` and `next-yours`), `Escape`
interrupt the running turn. A card never takes focus by itself, so a
`y` typed into the composer as a card appears answers nothing; the
human focuses the card (`C-Space` or the pointer) and then answers `y`
or `n`.

The window is operable through td-ui's driven control socket (td-ui/DESIGN.md,
"The semantic seam"), which is how the native compositor tests and an
agent drive it. That socket can answer cards, so it is created under the
caller's runtime directory with the toolkit's ownership contract, and no
jail instance is ever given that directory.

The window is a process of its own; the broker and the conversation
processes draw nothing (§2).

**The list and focus.** A row shows its conversation's state
(`starting`, `idle`, `restarting` or `failed`; a closed one shows
none), and `C-n` opens the chooser of §7 ("Templates"). `F6` and
`S-F6` move the focus between the list, the transcript and the
composer, and `Return` on a list row opens it. The transcript holds
what td-ui's message list bounds it to (16 MiB of text); past that it
drops its oldest messages an eighth at a time and says so, and the log
keeps every one. The split's share is the file `layout` in the state
directory. The driven control socket is opt-in, `--control-socket
PATH`.

**The list's tree.** The list's top rows, groups, are Empty,
Directory… and each configured template in the order written, always
shown; then, only while a conversation names one, each template no
longer configured, `NAME (not configured)`, by name; then `No
workspace`, while a conversation has none. Under each group
are its conversations, archived ones only while they show, the most
recently active first; under each conversation, its background
processes, then its sub-agents, the most recent first. A press on a
group, or `Return` on one, starts a conversation from it at once as the
chooser of §7 would: Empty a scratch one, a template its own, through
the admission card when its remotes ask one; Directory… opens the folder
chooser. Once one has started, however it was started, its composer
takes the focus for its first message; one refused before it is made
leaves the focus where it was, so nothing typed for it goes to another.
One no longer configured starts none and says why in a note, as does `No
workspace` while the jail runs. Without the jail, the groups listed are
those conversations are in, in the same order, and `No workspace`,
always, which alone starts one, with none, as `C-n` does; the others say
why. A second press on a group within 400 ms is the same start, so a
double press makes one conversation. The arrow keys move over groups and
start nothing. A group or a conversation with rows under it folds them
away from its disclosure box, or `Left` and `Right`, until unfolded, a
template's fold kept by its name whether it is configured or not; the
window keeps what is folded until it exits, letting go of a deleted
conversation's. Opening a conversation unfolds its group, so its row
shows and is selected. The rows are `ui::Item`s, a group, a
conversation, a process, a sub-agent or a conversation's earlier
sub-agents, each with an id it keeps while it is listed, so the tree
table's view, which it keeps by id, stays put as rows come and go above
it; the items and the drawn tree change together, or not at all when the
tree is refused. The selection is kept by item. `S-F10` with a group
selected opens the open conversation's menu, and a right press on a
group opens none. `C-n` keeps the chooser for the keyboard, and
`C-PageUp`/`C-PageDown` still go by activity, not by the tree.

**Sub-agents in the list.** A sub-agent's row
(`Item::SubAgent`, its conversation and its `Task` event's sequence
number) reads `KIND: PROMPT`, the prompt's first line that is not blank
cut to 200 characters (`store::MAX_TASK_PROMPT`), and says `running`
while its `task` call has no result heard and its conversation's turn
runs, so one whose process left its turn open is not. At start-up the
window reads, on a thread of its own and the most recently active
conversation first, each log's sub-agents (`store::read_tasks`): a line
at a time, never the log whole, parsing only a line that holds the
string `"task"`, as a `Task` event's kind must however it is spaced, so
none is passed over (another event's line may hold it too, and is parsed
and let be), and finding none in a log not yet made; each poll lists
what has been read since. Whether one runs is only ever heard. From then
on they are heard, from the open conversation's events and the others'
alike, a `Task` adding one and a result to its call ending it; a log
read and one heard merge by sequence number, so none is listed twice;
each is kept by its sequence number, and the running ones by their call,
so neither a merge nor a result looks through the others. A conversation
shows its 20 most recent (`MAX_SUB_AGENT_ROWS`), then a row, `N earlier
sub-agent(s), in its log`, which opens the conversation, so a long-lived
one cannot fill the list past the tree table's bound. While the open
conversation's log is replayed, to its `last` or as the window reads it,
the list is rebuilt once, at its end (`relist`), not for each event that
changes a row; a background conversation's events still rebuild it each,
as before. A press on one, or `Return`, opens only that sub-agent's
transcript, the row kept selected unless the opening was refused. Its
prefix, prompt, streaming and logged replies, tool activity, approvals
and limit notes are shown there; the parent and other sub-agents'
messages are left out. Opening the parent row returns to its transcript.
Switching views within the open conversation replays the durable log
locally, without restarting its process or changing any stored event or
model context. Sending a message or command, compacting, or retrying
from a child view first returns to the parent transcript, where the
resulting exchange shows. Once replay ends the sub-agent's start is
focused; a start evicted from the transcript is said to be in the log
alone. A jump not yet made is dropped when another conversation opens.
Its menus are the open conversation's, as a group's are; it is folded
away with its conversation's processes.

**Turns in the window.** A row's state may also be `running`, while
a turn is under way. A reply shows as an `assistant` message: its
reasoning in a collapsed section, its text, and its usage as the
message's status (prompt tokens with cached and written, completion
tokens, and cost). It carries a verdict only when it ended otherwise
than by answering or calling tools (`stop`, or `tool_calls` with
calls). A turn whose outcome is `replied`, or `replied` qualified,
leaves the person's message unmarked; any other marks it (`no model`,
`stopped at a limit`, else `not answered`), and one a restart cut short
marks it `interrupted`. A turn that ended other than plainly `replied`
or `no model` adds a notice saying why (`turn`, or `review` or
`compaction` for those), a qualified `replied` included, but for a
compaction that ended `compacted` or a review that ended `reviewed`;
one a restart cut short adds none unless it was a compaction. One that may pass (a 502 or 503, a
transport failure, an error inside a 200) adds that `C-r` asks again,
and the status row says so until it does; `retry` is the driven
action. The status row is the state, the retry hint and a notice, then
the open conversation's model, the context its last turn request used
against the model's length from the models list (`ctx -` before
either is known), the conversation's cost and the day's spending across
conversations, each against its limit where one is set, the key's
credit, the mode, `no limits` (the resource limits of §8) and `0
background` (the background processes of §12).

**Streamed replies.** A streamed reply is drawn as it arrives: its
first delta adds an `assistant` message with the status `streaming`, its
reasoning a collapsed section before its text, and each later delta is
appended to its section, the reasoning's through the list's `append`,
the text's drawn again whole as Markdown (§4, "Markdown"); reasoning
that comes after text draws the message again with its section first.
When the reply is logged the message is settled: kept as drawn, its
reasoning left open or closed as the human left it, when its sections
are the logged reply's, and replaced by the logged reply otherwise. A
transcript at its limit mid-stream makes room as for a new message,
dropping its oldest; a reply it still cannot draw is marked `cut short`,
its later deltas dropped, and the logged reply replaces it; one the
transcript cannot hold even so stays as drawn with the verdict `cut
short`. A reply logged incomplete (§5) carries the verdict `incomplete`;
one whose process fails mid-stream keeps what was drawn, marked
`interrupted`, until a restart draws the transcript again from the log.
While the open conversation's turn runs, `Escape` asks it to interrupt
and the status row says so; otherwise `Escape` is the focused widget's.
`interrupt` is the driven action. The turn's `td-agent` message then
says that the stream was closed but that not every provider stops
generating, or billing, when a stream closes, and that `C-r` asks again.
A turn whose reply is logged and whose title is being asked for (§13)
does not hear an interrupt: the title request is short and counted.

**The todo list.** The open conversation's todo list is drawn
above the composer, over the chrome, collapsed to one line: how many
items are done of how many, then the item in progress, or the first
pending, with its mark (`[ ]` pending, `[>]` in progress, `[x]` done,
`[-]` cancelled). `C-t` shows the whole list, a line an item and at most
twelve lines, the last saying how many more there are, and collapses it
again; `C-S-t` clears it, which the conversation logs. `C-S-p` pauses or
resumes the open conversation (§3); the list and the status row say
`paused` while it is. `C-p` stays the composer's. The driven actions
are `pause`, `todo` and `clear-todo`. The transcript shows a message
from another conversation under its sender, a report an older log
holds with its status, and one held with the verdict `held: paused` or
`held: wake budget`; it gets the status of the turn it starts as a human
message does. A step's tool activity is folded by default
(`activity.rs`): a reply that calls tools carries one collapsed section
whose title is a line for all its calls, at most 120 bytes, in the order
their kinds first came (`read 3 files · grep ×2 · edited tools.rs (+2
−3) · ran cargo test…`), files told apart by whole path and named by
their last part, a patch's lines counted by their marks, a command
left running said as `started`, and a call with nothing to name said
by its tool; expanded, it names each call, an edit's, write's or
patch's lines as a diff, a sed call's script and files, a command's
text, each call within 40 lines and the step within 240. A result says
nothing unless it failed, then a `td-agent` notice of its first line;
an approval the mode, a rule or the classifier gave says nothing, and
the person's answer, a refusal and a question are said as before. A reply
with calls and no text stands on its reasoning's summary, the
`reasoning.summary` entries of its `reasoning_details` or else the last
paragraph of its reasoning; with neither it has no text, its calls'
line saying what it did. Conversation →
`Show tool activity`, checked while it shows, draws the open
conversation again from its log with each call whole: a `tool calls`
excerpt naming each call with its arguments, each result a `tool NAME`
block, an excerpt of the result whose copy action copies the whole,
marked `error` when it is one, and every approval. A stream's frame
for a reply the redraw already showed whole draws nothing. It holds
for the window's life and is not saved. A pause, a resumption and a cleared
list are `td-agent` notices. A message sent while a turn runs is taken
into it at its next step (§2), and until its process takes it, it
shows above the todo list, in the strip under the transcript, so an
open list cut off at the strip's bound never hides it: a line each, at
most three, the last saying how many more: `queued: ` and its first
line while a turn runs, or `sending: ` while none does. The lines are
the supervisor's `pending`, which the window reads after each poll, so
a restart's resend keeps them.

**The File menu.** A menu bar, td-ui's `chrome::Bar`, takes
the window's top row, and the split lies under it. Its headers, `File`,
`Conversation` (below) and `Help`, in that order, open td-ui's shared
menu controller (td-ui/DESIGN.md, "Shared menu controller") in adaptive
fit, as td-mail's Folder menu does. `F10` opens File, as it opens
td-editor's menus, a press on a header opens its menu, and `Left` and
`Right` move between them. While one is open the
window routes its keys and the pointer to it, td-editor's set: `Up` and
`Down` move, `Return` or `Space` chooses, `Escape` or `F10` closes it,
every other chord is consumed, as is a hover, a press outside closes it
and goes no further, and a focus loss or a resize closes it. It is
painted after the window's frame. File's items are:

- `New conversation…`, shown with `C-n`, which does what `C-n` does:
  the template chooser of §7;
- `New template…` and `Edit template…`, which open the template dialog
  and the list of templates made in the window (§7, Templates made in
  the window); they have no chord;
- `Set OpenRouter key…`, which opens the key dialog below; it has no
  chord;
- `Prompts…`, which opens the prompts the person may replace (§13, The
  person's prompts); it has no chord;
- `Export diagnostics`, the diagnostics export (below,
  "The diagnostics export"); it has no chord;
- `Messages…`, shown with `C-S-m`, which does what `C-S-m` does: the
  Messages window (below, "The Messages window");
- `Quit`, which closes the window as the compositor's close does, what is
  running going on (§2); it has no chord.

The header `Help` is td-ui's `keys::BUTTON`, and its one item, `Keys`,
is `keys::ITEM`: it shows the key list below, as `F1` does, and shows
`F1`. A shortcut File shows is a chord the window binds, which a test
holds; Help's `F1` is td-ui's window's own chord, which the program
never sees. Pausing and the todo list are the open conversation's, not a
file's, and stay chords only. The driven actions include `menu` (`F10`)
and `set-key`, which has no chord and opens the dialog through the
item's own path; the driven state holds `menu` (`open` or `closed`),
`dialog` (`none`, or the part the dialog's keyboard is on: `entry`,
`cancel`, `save`, or `replace` while the confirmation below asks) and
`entry`, the masked entry's length, never its text.

The key dialog is modal over the window: while it is open it has every
key and the pointer, and no widget under it shows focus. It is composed
from td-ui's widgets as td-pass composes its PIN prompt: a bordered
chrome panel, centred and at most 72 cells wide, holding a title, what
it does and where the key is stored (§6), wrapped to at most six rows,
an `entry_model` in its masked mode painted by `chrome::TextEntry`,
three rows for a refusal or a warning, wrapped, and `chrome::Buttons`
Cancel and Save.
`Tab` and `S-Tab` move between the entry, Cancel and Save; `Return`
acts on what has the keyboard, the entry's being Save; `Space` presses
a focused button; `Escape` cancels. `C-v` and `S-Insert` ask the
clipboard for its text, which goes to the entry trimmed of the
whitespace around it, a trailing newline included. That paste is the
dialog's even when it comes after the dialog closed, and is then
dropped with a notice, never given to the composer, until the
window's clipboard says it gave it up (the control seam's inputs never
release it); any other paste
that comes while the dialog is open is dropped too. `C-c`,
`C-x`, `C-Insert` and `S-Delete` are refused by the masked entry, which
says so, and the clipboard is never asked to take anything. A press
and a release on one button choose it; a press on the entry puts the
caret there and a drag selects; a press elsewhere is consumed. The
row under the entry says why the text is not a key as it is typed or
pasted, and why Save refused it (§6). When a key is stored already,
td-ui's confirmation dialog asks `A key is already stored; replace
it?`, Cancel first; it is placed centred, or else at the window's top
or foot, wherever its Replace is not under the press that saved, as
td-ui's confirmation contract asks. Cancel keeps the stored key and the
dialog's text. The dialog closes when it is cancelled or the key is
stored, and its entry is cleared first, its bytes zeroed; a write the
window refuses keeps it open with why. A window too small for it
refuses to open it, and one resized too small closes it, cleared, each
with a notice.

The masking is td-ui's display option and no trust boundary
(td-ui/DESIGN.md, "Invariants"), and the dialog is not on the
compositor's secure-attention path. It collects no secret that
authenticates the human (principle 7's PINs and passphrases): the key
is a bearer credential the human copies from their provider, the bytes
the key file holds, which any process of theirs can read on the
host launch the dialog serves. Masking keeps it off the screen and
out of what the window shows the driven seam; it does not stop another
client drawing a look-alike. On td it serves as well, td-agent being a
program of td's account there (§8), with that residual: a jailed
application's window could imitate it, and a key typed into the
imitation is the application's.

Without a key the status row says `no key: F10` after the state, until
one is stored, when a note says where it was stored and that every
conversation uses it from now on.

**The Messages window.** The status row keeps to items of a fixed width:
the state, `C-r asks again` while a turn may be asked again, else
`Escape stops` while a turn runs, `no key: F10`, a count of the notes
not yet read (`2 new messages: C-S-m`), `workspace: C-S-w` for a
repository workspace (§7, "The workspace card"), the mode and the
network policy (§10), the model and effort, the context, the cost, today
and the credit, `no limits` and `0 background`. A row too narrow for
them all keeps whole items and never cuts one
(`status_fitted_parts`): it lets go of the background count, `no
limits`, the credit and today, from the last; leaves the provider off the model's name (`claude-opus-5.5` for
`anthropic/claude-opus-5.5`); lets go of the cost and the context, then
the hints to keys (the workspace card, the unread count, `Escape stops`
or `C-r asks again`); leaves off the effort, then the mode's `classifier
without Jev`; lets go of `no key: F10`, then the model, whole, then the
network, then the mode, which say what runs unasked and so outlast it;
and cuts the state with an ellipsis only when it alone does not fit. The
row is drawn as td-ui's segments (td-ui/DESIGN.md, `chrome`), as wide
as that line, so it fits as the line does: the state, the hints,
`unconfined: no jail` and `all allowed`, the mode, the network and the
model from its start; the context, the cost,
today, the credit, `no limits` and the background count at its end.
The mode, the network, the context, the cost and today carry their
word as a quiet label (`mode`, `network`, `ctx`, `cost`, `today`)
before their value; the context has a meter under it, its tokens used
of the model's length, once both are known. The state is an alert
while the conversation has failed or its far side cannot be reached;
the retry hint, `no key: F10`, `unconfined: no jail` and `all allowed`
are warnings. The control socket reports the whole line, each item with
its label, joined by ` | `. The controller streams the same ordered
items the window collects to fit the row. If collecting them fails,
the window drops the partial list and shows `status unavailable` in
the alert colour where the row has room. A note (a refusal said by name, a
step done, a background conversation's notice under its title) goes to a
log of the last 500, each with the time it came and kept whole up to 16
KiB, a longer one cut and saying so. `C-S-m` or File → `Messages…` opens
the Messages window, modal over the body as the picker is: a title row
and td-ui's message list (td-ui/DESIGN.md, "Shared message list"), a
note to a message headed by its time in UTC, oldest first and following
the newest, its keys the transcript's (`C-c` copies the selection,
`C-S-c` the focused note); `Escape` or `C-S-m` closes it. Opening it
reads every note, and a note that comes while it is open joins it, read;
a paste while it is open is dropped and said. A held `Escape` or `C-S-m`
closes nothing; only a press does. It does not open over another modal,
and the key dialog replaces it. It always opens, so what it holds is
never out of reach: where its list has no room it says so under its
title and lays the list out once a resize gives it room, and a window
too small for the split still draws it. A note the list refuses past its
bounds takes the oldest shown with it, as the transcript's do, and the
list keeps no more notes than the log. The workspace a conversation
works in is given by its group; the workspace card and deletion question
name directories whole. The list's default share is a third of the body,
and its one column expands and contracts with that pane, reserving only
the scrollbar gutter. The driven action is `messages`, and the state holds `notes` (`open` or `closed`), `unread` and `note`, the newest note
whole on one line.

**Row menus.** A right press on a conversation's row (td-ui's
`Context`, td-ui/DESIGN.md, "Widget window") opens its row menu at the
pointer: `Archive`, or `Unarchive` for an archived conversation, then
`Diagnostics`, a submenu whose `Export this conversation` writes that
conversation's diagnostics archive ("The diagnostics export",
below), then `Delete…`, which puts the deletion question of that row's
conversation, open or not. `S-F10` opens a row's menu under its row, at
the list's corner when the row is out of view: with the list focused,
the selected row's, so the keyboard reaches an archived conversation,
and otherwise the open conversation's; it closes an open row menu as
`F10` closes the bar's. The list keeps the row selected through updates, so the
keyboard's place holds until the human moves it or opens another
conversation. A right press elsewhere opens nothing, and opening a row's
menu does not open its conversation. The row menu is td-ui's shared menu
controller in its context kind, held in the bar menu's place while it is
open, so it takes the keys and the pointer as the bar's does and a right
press with either open closes it; the bar's comes back when the bar next
opens. An archived conversation (§7) leaves the list until Conversation
→ `Show archived`, checked while they show, shows archived ones too,
their state `archived`; opening one is refused with a note naming
Unarchive, `C-PageUp` and `C-PageDown` pass over it, and the window
starts with the most recently active conversation not archived. The
driven actions are `row-menu` and `show-archived`, and the state holds
`archived` (how many there are), `shown` (`all` or `unarchived`) and
`row-menu` (the conversation the open row menu is of, else `none`).
`show-activity` is Show tool activity's, and the state's last value is
`activity` (`shown` or `folded`).

**The key list.** `F1` shows td-ui's key list over the
window (td-ui/DESIGN.md, "Key list"). Its first section is every chord
of the driven action table, `control::BINDINGS`, with its help line, so
the list and the table an agent reads are one source; `set-key`,
`model` and `export-diagnostics`, which have no chord, are the File and
Conversation menus'. The section is titled `Global`. Then come the
focused widget's keys (the conversation list's, the transcript's or the
composer's) and the other two's, listed beside `ui::App::key`. Every
row is spelled as td-ui's keymap spells chords, which `keys::check`
holds under each focus, and Help → Keys adds no row: td-ui's own Window
section lists `F1`. The control socket delivers its keys to the
window's state, not through td-ui's window, so an `F1` sent there opens
nothing.

Help → Keys opens the list only when td-ui's window's own input chose
it, the live pointer or the physical keyboard (td-ui/DESIGN.md, "Key
list"). The choice cannot tell its origin where the menu carries it out:
the window and the control seam both deliver to `App::input`. So the
window delivers through `App::input_live`, which clears the choice
before the input and reports it after, and `Session` answers
`take_show_keys` from that alone; the seam's `F10`, `Right` and
`Return`, or its presses, choose the item and show nothing, and the
choice they leave is cleared before the window's next input.

**The Conversation menu.** Each conversation has its own
model and reasoning effort. The configuration's `model` and
`reasoning_effort` (§15) are what every conversation starts with and
keeps until the human chooses otherwise, and a choice is the open
conversation's alone: it moves to no other, and the configuration file
is never written. The default model, which
a conversation with no model of its own uses, can be chosen from the
window too (below).

- **The menu.** The bar's second header, `Conversation`, lies between
  `File` and `Help`. Its first item is `Stop turn`, shown with
  `Escape` and enabled while a turn runs, which does what `Escape`
  does. Then come `Model…`, which opens the picker below, and
  `Effort`, a submenu of every effort §15 admits (`none`, `minimal`,
  `low`, `medium`, `high`, `xhigh`), the open conversation's checked.
  Choosing one asks for it at once. `Routing` follows, a submenu of
  the routing modes the review command takes (`balanced`, `cheapest`,
  `floor`, `fastest`, `nitro`, `latency`, §2), the open conversation's
  checked, the configuration's `routing` (§15) until one is chosen;
  choosing one asks for it at once, said `routing nitro, from the next
  request` once logged (§5, Routing). `Model…`, `Effort` and `Routing`
  are off with no conversation open, and `Effort` is off for a model
  whose cached `supported_parameters` lacks `reasoning`, since it would
  not be sent (§5). `Show tool activity` (§4) follows `Show archived`,
  last. The
  menu shows state, so the window builds it again, at a new
  revision, from the state of the moment each time it opens, by `F10`
  or a press on a header; while it is open nothing rebuilds it.
- **The picker** is td-ui's finder (td-ui/DESIGN.md) over the cached
  models list, modal over the window's body as td-mail's attach chooser
  is: a title row saying what it is for, a filter entry, the list and a
  status row. Its entries are every model of the list, sorted by id,
  each with its price in dollars per million prompt and completion
  tokens as its meta (`$3/$15`, `free`, or nothing where that would not
  fit a row's 16 bytes). A model that does not list `tools` or
  `max_tokens`, which every request sends (§5), is shown greyed and
  cannot be chosen, and the status row says why. The conversation's
  model is marked and selected when it opens. Typed characters filter by
  the words of an id, as the finder filters; `Up`, `Down`, `PageUp`,
  `PageDown`, `Home` and `End` move; `Return` or `C-Return` chooses the
  selected model, as does a second press on the same row within 400 ms,
  with no other input between; `Escape` closes it with nothing chosen,
  and every other chord is consumed. While it is open it has every key
  and the pointer, no widget under it shows focus, and a paste is
  dropped with a notice. It keeps the chosen effort. With no models list
  yet it does not open, and a notice says the list has not been fetched;
  a window too small for it closes it with a notice; opening another
  conversation, or the key dialog, closes it.
- **The choice** goes to the open conversation's process as a `choose`
  frame carrying the whole choice, a model and an effort each or null
  for the configuration's, both checked as §15 checks those keys. The
  window builds each choice on the last it asked for, so choosing a
  model and then an effort before the first is logged asks for both.
  The process takes it between turns as a setting, as it takes a key:
  before queued messages and pauses, in the order settings came. It
  logs it as a `choice` event, writes it to `meta` (§6) and syncs; its
  next request uses it. A choice made while a turn runs applies from the
  turn after.
  The log is the record: `meta` follows it, and a process that died
  between the two is put right on the next open, as pausing is. The
  window shows the choice when it hears the event, with a notice in the
  transcript naming the model and effort (or `no reasoning`) `from the
  next request`; the
  history tools show the event to a model as the person's choice.
- **Desktop model…** in Conversation opens a separate finder for Super+A.
  List only priced models advertising image and audio input, tools,
  max_tokens and a nonzero output budget. The broker checks this again
  on selection and saves the validated ID in `desktop-model` in the
  state directory. Use the regular default until a desktop model is
  selected. Conversations keep their existing model settings.
- **The default model.** `Default model…`, an item of the same menu,
  on with or without a conversation open, opens the same picker titled
  for the default, the default marked and selected. A model chosen
  there is saved as `default-model` in the state directory (§6), with
  the configuration's `model` it was set over, and replaces that
  `model`: the window sends every conversation's process a fresh
  `Setup`, which it takes between turns as it takes a key, so new
  conversations and those with no model of their own use it from their
  next turn. What it is set over is the configuration's `model` key as
  the file says it at that moment, read again, or that the key is left
  out, so a change to td-agent's built-in default is no edit. At start
  the saved default holds while that key is unchanged; a `model` edited
  since is the newer and wins, and the window forgets the saved default
  and says so in a notice. The configuration file is not written.
- **Refusals** that name where a model was set (§5) say `the
  conversation's model (Conversation → Model…)` for a chosen one, and
  `` `model` or the default model (Conversation → Default model…) ``
  otherwise.
- **The status row** names the open conversation's model and then its
  effort (`anthropic/claude-sonnet-5.5 medium`), or `no reasoning` for
  a model that does not take one, and its context length is looked up
  for whichever model that is.
- **Driven.** The actions include `model`, which has no chord and opens
  the picker through the item's own path; the state holds `picker` (the
  selected model, `nothing`, or `none` when closed), `query` (the
  filter), `model` and `effort`; and `default-model`, which opens the
  default's picker, and `desktop-model`, which opens the desktop picker.
  The state includes `picking` (`desktop`, `default`, `conversation`, `template`
  for the template chooser of §7, or `none`) and `default`, the default
  model.

**The system context.** The transcript shows what every
request begins with. Its first message, headed `system`, is the
conversation's prefix (§6, §13) read back: a section `system prompt`
holding the system message's text, and a section `tools (N)` listing
each tool's name and description, folded. The message itself is folded
to its header, so it costs one row until the human opens it, which a
press on its header or the transcript's fold key does, as any message's.
Its copy gives the prefix's exact bytes, the tools' parameter schemas
included. A `prefix` event (§6) adds another such message where it was
logged, marked `replaced from here`, since every request after it
begins with that one. A prefix of the older array form shows its
messages, and one the window cannot read shows a line saying so, its
copy still the bytes; an empty one, of a conversation that has not yet
made a request, shows nothing, and its first request's `prefix` event
shows it. The `hello` frame (§2) carries the prefix file's text, or
null when it is past the 128 KiB a human's message may be, which the
frame holds escaped; the window then says the system context is not
shown, as it does when the file cannot be read. A conversation the
window adopts mid-turn, whose log the window reads itself, has its
prefix file read by the window too, within the store's 1 MiB bound on a
prefix. The transcript drops its oldest messages first when it is
full (the log keeps them all), so in a long conversation the system
message goes before any other, and opening the conversation again
shows it again. A prefix of more messages than a message holds
sections shows the first fourteen and says how many more there are.

**Deleting a conversation.** Conversation → `Delete
conversation…` deletes the open conversation for good, whichever it is;
it is off only with none open. A row's menu asks it of that row's
conversation, open or not ("Row menus", below).

- **The question** is td-ui's confirmation dialog (td-ui/DESIGN.md),
  modal and centred over the window's body: it names the conversation
  by title and id and says that its log, todo list, cost record and the
  messages waiting for it are removed from the machine, that what it
  sent to other conversations stays in theirs, and that this cannot be
  undone. `Cancel` is focused first, so `Return` alone deletes nothing;
  `Tab` reaches `Delete`. `Escape`, opening another conversation, the key
  dialog, or a window too small for it closes it with nothing deleted.
  While it is open it has every key and the pointer, and a paste is
  dropped with a notice.
- **The deletion** is the window's, and never a model's, in this order:
  the conversation's processes, open, in the background or retiring,
  are killed and waited for; its ledger reservations go; then the store
  deletes its directory (§6). The store takes the conversation's
  lock first, so it never deletes under a writer, holds it to the end,
  and renames the directory out of the list before removing it; one
  whose directory was never made is deleted already. Only then does
  what the outbox holds for it go. The window drops its row and, when it
  was the one open, opens the most recently active conversation left,
  or none. A deletion refused before
  the rename says why, and the conversation stays whole: the human's
  messages it had not acknowledged are parked for its next process and
  the outbox keeps the others'. Once renamed it is deleted; files a
  removal left are removed at the broker's next start, and messages the
  outbox could not remove at its next load.
- **Driven.** The actions include `delete-conversation`, which has no chord
  and asks through the item's own path; the state holds `confirm`
  (`none`, or where the question's keyboard is: `details`, `cancel` or
  `delete`).

**The diagnostics export.** File → `Export diagnostics`
writes one archive a human can attach to a report: everything td-agent
keeps that bears on what it did, and never the key file.

- **What it holds.** Every regular file beneath the state directory
  (§6): each conversation's `meta`, `prefix` and `log`, the outbox, the
  models cache, `spend`, `layout` and the remotes admitted on cards, a
  crash's leftover temporaries,
  under `td-agent-diagnostics/state/`; the configuration file as
  `td-agent-diagnostics/config`, copied as written, so the notice and
  the manifest say to read it before sharing; and a generated
  `MANIFEST` naming the version, the time, the kernel, the two
  directories, what a conversation's `prefix` file is (the prompt it
  was made with, which a `prefix` event in its log replaces for every
  turn and compaction request after; a title or classifier request
  carries its whole prompt in its head), how the key was kept out, every file taken with its
  size, and every file left out with why, in order of name. td-agent
  writes no log of its own beyond the conversations' but `serve.log` (§2),
  which the export takes as it takes any file of the state directory: every
  message given back to the composer is written whole to it, so one the person
  then deleted can be in an export, as a sent one is in its conversation's log.
  The broker's sockets are listed as left out.
- **The key.** Three things keep it out, each enough alone. The key
  file, its temporary (a crash during a replacement leaves the new key
  there) and the directory holding them are never taken: a file of
  either name is left out wherever it is, a file that is either under
  another name (a hard link, or the configuration linked to it) is
  known by its device and inode, and so is the directory, should the
  state directory be it or hold it. Every key the window has held, the
  one it started with and each the dialog stored, and the stored one
  read again through §6's checks, are looked for: a file holding one,
  as written or as a JSON string escapes it, is left out. A stored key
  that cannot be read again stops the export when the window holds no
  key either; otherwise the manifest says it was not looked for. A key
  replaced in an earlier run is not looked for.
- **What else is left out.** A link (the configuration is followed, as
  §15 reads it), a file that is not regular (each is opened without
  waiting and checked by its descriptor, so a FIFO swapped in never
  blocks the export), one past the log's 256 MiB bound, one deeper than
  four directories, the person's pictures (`pasted/` and each
  conversation's `pictures/`, §6, which may show anything and which the
  log names by reference), and anything past 1 GiB in all; the walk
  considers at most 100,000 names, and the manifest counts the rest.
- **The archive** is ustar, written by td-agent itself, members mode
  0600 with uid and gid 0, a name past ustar's 100 bytes split into its
  prefix field. A file that cannot be written into it ends the export,
  since what follows would not be an archive. It is written as
  `td-agent-diagnostics-<UTC time>.tar.part`, made new with mode 0600,
  synced and then linked to its name without the `.part`, which
  replaces nothing (renamed, once the name is free, on a file system
  with no hard links), in `~/Downloads` when that is a directory, else in
  the home directory. A name already taken, finished or not, gets a
  `-1`, `-2` and so on, so a quit mid-export leaves only a `.part`.
- **Compression** is the host's, not td-agent's: `zstd -q -c`, else
  `gzip -q -c`, found on `PATH`, run directly with no shell, the archive
  its standard input and its standard output a second `.part` file
  td-agent makes new with mode 0600, synced and linked into place as the
  archive is, after which the archive is removed. A program the host
  lacks is passed over, and one that fails gives way to the next, its
  first line of standard error kept; with none that works the plain
  archive stays and the notice says why.
- **The window** runs the export on a thread of its own, says
  `exporting diagnostics…` and, when it ends, where the archive is,
  how many files it took and left out, and to read it before sharing.
  One runs at a time. The driven actions include `export-diagnostics`,
  which has no chord.
- **One conversation's.** A row menu's Diagnostics → `Export this
  conversation` ("Row menus") writes the same archive scoped to
  that conversation, open or not: of the state directory it takes only
  `conversations/<id>/` and `outbox/<id>/` (the messages queued for it;
  its own unsent ones are in their receivers' and in its log), each when
  present, under the same rules and key checks, beside the
  configuration and the manifest, whose `scope:` line names the
  conversation and says no other's files and none of the state
  directory's shared ones are taken; its wire records (§6) are taken
  here alone, the whole export leaving every conversation's `http/`
  out, saying so (the whole export's says the whole
  state directory). Each step to them is checked as the whole walk
  checks a directory it enters: a link, or the key's directory under
  another name, is left out, said why, and a conversation that is not
  there is said not to be. It is named `td-agent-conversation-<id>-<UTC
  time>.tar`, and its members lie under that name. It shares the whole
  export's one-at-a-time thread, place and notices, the notice saying
  it holds that conversation's files; through the control seam it is
  reached by `row-menu` and the menu's keys.

## 5. Model client

**Dialect.** OpenAI Chat Completions as OpenRouter serves it at
`POST https://openrouter.ai/api/v1/chat/completions`. The base URL is
configuration, so another OpenAI-compatible endpoint is the same code;
because fetchd refuses loopback and link-local destinations, a model
server on the local machine is not reachable this way. OpenRouter's
Anthropic Messages and beta Responses endpoints are not used: the first
covers only Anthropic models, the second is stateless anyway. The
classifier's first stage uses OpenRouter's decisions endpoint,
`/api/alpha/decisions`, instead (§11).

**Headers.** `authorization: Bearer KEY`, `content-type: application/json`,
and the attribution pair `http-referer` and `x-openrouter-title: td-agent`.

**Request.** `model`, `messages`, `tools` (on every request, follow-ups
included, since OpenRouter requires them), `max_tokens`, `reasoning`
with an effort from configuration or the conversation's own choice
(§4), and `provider: {require_parameters:
true}` so a request is never routed to a provider that would silently
drop `tools` or `reasoning`. That routing is why every member a request
carries, but `model`, `messages`, `stream`, `provider` and
`cache_control`, which OpenRouter does not route on, must be one the
model's `supported_parameters` lists: a member no endpoint lists routes
the request nowhere, and OpenRouter answers 404, "No endpoints found
that can handle the requested parameters". So `reasoning` is sent only
to a model that lists it; a conversation's model that does not list
`tools` or `max_tokens`, which bounds what a request may cost, is
refused by name before any request, and a title model that does not
list `max_tokens` is asked for no title, with a notice saying why; and
nothing optional is sent. There is no
`parallel_tool_calls`, which few models list (none of Anthropic's,
OpenAI's or Google's), and no `tool_choice`, which some do not
(Amazon's Nova, for one) and whose `auto` is the default when `tools`
are sent, but in a turn's last request at a limit, which says `none` to
a model the models list says takes it ("Spending limits", below). A model that runs calls in parallel does so unasked.
`provider.data_collection` is configuration (§15); the shipped default
is `deny`. Jev's request carries no `provider` (§11).

**Responses.** `finish_reason` is one of `tool_calls`, `stop`, `length`,
`content_filter` or `error`. Each `tool_calls[i].function.arguments` is a
JSON string, parsed under a bound; a call whose arguments do not parse
gets a tool-result error naming the parse failure, never a guess. The
calls in one response are approved and run one at a time, in the order
given, and each gets exactly one `tool` message with its `tool_call_id`,
in that order.

**Reasoning echo.** An assistant message's `reasoning_details` array is
stored once and replayed byte-identical on that message in every later
request. OpenRouter requires the sequence unmodified, and some providers
reject a tool-call continuation without it (Gemini's thought signature).
From a whole response it is the raw byte span of the array, spliced, not
re-encoded from a parse; from a stream it is the array as assembled from
the deltas, serialized once. Either way td-agent never re-encodes a stored
array afterward.

**Prompt caching.** Every request is the conversation's stored prefix plus
its messages (§6, §13). For `anthropic/*` models and `~anthropic/*`
aliases the request carries top-level
`cache_control: {type: "ephemeral"}`. Other providers cache automatically. Cached and cache-write token counts are shown in the turn's
usage.

**Usage and cost.** The final response, or the final chunk when
streaming, carries `usage`, including `cost` in credits. It is recorded per
request and summed per turn, per conversation and across conversations.
`GET /api/v1/key` supplies the remaining credit for the
status row. `GET /api/v1/models` is fetched at startup and cached in the
state directory. It supplies `context_length`,
`top_provider.max_completion_tokens`, `pricing`, and
`supported_parameters` and `reasoning.supported_efforts`; a model lacking `tools` or `max_tokens` is
refused for a conversation with that reason.

**Output limits.** `max_tokens` counts reasoning and visible text
together, and on a model with a reasoning budget an effort is a share of
it: 10% at `minimal`, 20% at `low`, 50% at `medium`, 80% at `high` and 95%
at `xhigh`. One function sizes it for every request (`limit.rs`), from the
text the request needs room for, the effort and the model's largest
completion:

| Request | Room for text | Never asks below | Effort |
|---|---|---|---|
| Turn, sub-agent step | 8,192 | 16,384 | the conversation's or call's |
| Their last at a limit | 4,096 | 8,192 | the same |
| Desktop round, caption | 13,107 | 4,096 | light |
| Compaction | four fifths of its bound (§14) | its bound | light, sized as `low` |
| Title | 256 | 256 | light |
| Classifier's second stage | 2,048 | 4,096 | none sent |
| Review | 6,553 | 32,768, or `--max-tokens` | `high` |

`max_tokens` is the room divided by the share the effort leaves, and at
least 1,024 tokens more than the room where the model reasons, since a
provider wants the limit above a reasoning budget that is never smaller;
with no effort sent to a model that reasons, half is taken as left. It is
at most 65,536 tokens, which a log line holds, and the model's largest
completion. So a turn at `medium` asks for 16,384 and at `high` for
40,960. The light effort is `low`, or the nearest of those the models
list's `reasoning.supported_efforts` names; it is sent wherever the model
takes `reasoning`, so that a model's own default does not use up the
limit. What a turn, sub-agent or desktop round asks for past "never
below" is given up before anything else is: where a spending limit
refuses it the smaller limit is tried, compaction (§14) counts the
smaller, and what the context has left cuts it.

A reply that ends at the limit (`length`) is read one way. With text and
no calls it stands, and is said to be cut. With neither, it is no reply:
it is logged incomplete, which no later request sends, the turn says the
limit was used up before an answer and offers `C-r`, and turn requests
ask for the largest limit any may until one is replied to, those that
failed notwithstanding. Where a spending limit has no
room for that, a request asks for what there is room for, within 1,024
tokens for the day's, down to the limit it never asks below. Of the
reply's tool calls, one whose arguments are empty or do not parse may
have been cut, so it is answered as not run, told to send less in one
reply, and the others run. A cut summary does not stand (§14).

**Spending limits.** Cost is known only after a response, so limits are
enforced by reservation. Before every request (acting, classifier,
compaction or title), td-agent reserves its worst case from the cached
pricing: the estimated prompt tokens at the highest prompt rate that could
apply (the cache-write rate where it exceeds the prompt rate), plus
`max_tokens` at the completion rate, plus any per-request fee. A request
whose reservation would carry the turn's accumulated cost past
`max_cost_per_turn`, the conversation's past `max_cost_per_conversation`,
or the day's total past `max_cost_per_day`, is not sent. A turn's step
so refused is replaced by the turn's last request, which tells the
model which limit and asks, without tools, where the work stands: what
it did, what is left, and the state of the files. It is a notification
(§3) the log keeps, then a request with `tool_choice` `none` (the tools
still defined, so the system prompt and tools stay cached, though on
Anthropic's models a changed `tool_choice` writes the messages' cache
again, which the reservation's cache-write rate already prices; a model
the models list does not say takes `tool_choice` is asked by the
notification alone) and `max_tokens` as "Output limits" gives, reserved and
refused like any other: it is sent only when it fits every limit. The
notification is logged only once the request fits the turn's and
conversation's limits and the log's room, the turn is not interrupted,
and the window has granted the day's, which is held for it, so that a
notification is not left unanswered; the reply is held to what was
reserved before it. It is not compacted for, nor pruned for when the
provider refuses its length; past the model's context it is not sent,
and it is never asked again (C-r would start the work over). A call its reply makes anyway is
answered as not run. The turn ends either way, its outcome beginning
`limit: ` and saying which limit and whether the model was asked, and
the window marks the message "stopped at a limit", neither answered
nor failed. The conversation's own prompt says each turn is bounded so,
and how it ends. A model without pricing cannot be reserved against
and is refused while a limit is set.

**Routing.** A conversation is routed as the configuration's `routing`
(§15), `balanced` by default, until the human chooses another from
Conversation → Routing (§4); the choice is logged as a `routing` event,
kept in `meta` and put right from the log at the next open, as a model
choice is, and it moves to no other conversation. Balanced sends the
request as above, priced from the models list. For any other mode, an
`~` alias first resolves through the cached catalog's `alias_target.slug`.
The endpoint lookup and request both name that concrete target, so the
price envelope cannot describe a different release. The conversation's
selected alias remains unchanged; balanced requests still send it. A
missing or invalid target refuses explicit routing until the catalog is
refreshed or a concrete model is chosen. Reviews and sub-agents resolve
explicit routing the same way. Any other mode is routed as the review
command's (§2), from one code path: the conversation process fetches the model's `/models/{id}/endpoints` on a
thread of its own, so an interrupt ends the wait, and keeps what it
found for 15 minutes for each model, mode and whether the turn would
send an effort. The turn's limits and capabilities are those of the
endpoints the mode may reach which take `tools`, a turn's least
`max_tokens` and, where the turn would send an effort and any does,
`reasoning`; its price is the dearest of every endpoint the mode may
reach, whatever it takes, so that a narrower request, a wrap-up without
tools or with a smaller `max_tokens`, stays within what was reserved.
Each request then names the `:floor` or `:nitro` variant or sets
`provider.sort` (`price`, `throughput`, `latency`), and sends that price
as `provider.max_price`, which bounds the prompt, completion and
per-request rates an endpoint may charge; cache-write and reasoning
rates it does not bound are reserved at the dearest the mode reaches. A
listing that cannot be fetched, has no eligible endpoint, or no price
stops the turn, saying how to go back to balanced. A compaction's
summary request (§14), a title and a classifier's request are sent
unrouted, priced from the list. Once a conversation has chosen a
routing, balanced included, it keeps it; the configuration's `routing`
is only where one that never chose starts.

The review command (§2) has no conversation and no day's ledger, which
the broker alone keeps: default reviews fetch the models list and
explicit routing/filter choices fetch eligible endpoint metadata (§2).
Each reserves as a turn does, its prompt estimated at one token per
three ASCII bytes and one per byte of anything else, at the highest
prompt rate, its `max_tokens` at the highest completion rate, and the
per-request fee; it is not sent when that alone passes
`max_cost_per_turn`, or when the model is unlisted or unpriced while
that limit is set. Without that limit, default diff-only reviews may leave the model
unlisted when the list is unavailable. Explicit routing/filter choices
require usable endpoint metadata even without a per-turn limit. What it spends is not added to the day's total; it
is said on standard error, and the provider's own key limit is the
bound across reviews. A `/review` differs: the
conversation that ran it reserves its cap with the window and charges
what its retained trace accounts (§15, "`/review`").

Repository reviews always require a listed, priced model supporting tools
and `max_tokens`. `--max-cost USD` caps the whole invocation, defaulting to
`max_cost_per_turn`, or $0.50 if that limit is disabled. Each request must
also fit the configured per-turn limit. Before each request its worst case
is reserved against the remaining total, counting the whole serialized
context (tools and escaped text included) at one token per UTF-8 byte plus
1024 framing tokens rather than the diff-only ASCII estimate. Reported
cost replaces that reservation, and missing usage or a failed request
keeps the reservation.
An explicit `--max-cost` on a diff-only review uses this byte bound too
and refuses a final reported charge above the limit.
No further model request is sent if it would exceed the total. A reported
charge above the cap stops the review. Pricing uses the model or selected endpoint metadata envelope,
not an independent guarantee about a provider's billing. The total and
request count are printed to standard error even when the loop fails.

**Errors.** 401 and 402 are shown and stop the turn. 429 retries with
bounded exponential backoff, honouring `Retry-After`, at most three times:
a rate-limited request was not run. 502 and 503 are shown with a retry
action rather than retried automatically, because a provider may have
generated, and billed, before failing. Anything else is shown with the
provider's message. With streaming, an `error` object can arrive inside a
200 stream; every chunk is checked for one.

**Transport and streaming.** `td-fetch 1` answers a request with one
buffered body by default, under a body cap and a five-minute deadline over
the whole exchange, which a request that does not stream uses. A turn
streams, in two layers:

1. **td-net:** the fetch service's streamed response mode. The
   request head carries `stream`, and the reply after its head is a
   sequence of `chunk N` frames ending in `end` or `error kind: reason`,
   read through the client module's `post_stream`. The five minutes are
   replaced by a two-minute idle deadline on every origin read and write
   and a thirty-minute total, both the service's
   (`applications/updates.md#td-mail-and-td-news`).
2. **td-agent:** an SSE reader over those frames. It handles `data:` lines,
   skips `:` comment lines (OpenRouter's `: OPENROUTER PROCESSING`), stops at
   `data: [DONE]`, and bounds each event. Tool-call fragments are assembled
   by `index`. Text and reasoning deltas are drawn as they arrive.

Interrupting closes the fetch connection. Not every provider stops
generating, or billing, when the stream closes; the interrupt says so.

**Requests.** A request that does not stream is made with
td-fetch-client's `post`, `stream` absent, the reply capped at 512 KiB so
it fits a log line. `http-referer` is `https://github.com/timmydo/td`.

- **The body** is `HEAD`, the prefix and the messages, in the shape
  "Tools in requests" gives. `HEAD` is the
  exact text of the other members, logged with the request: `model`,
  `max_tokens`, `reasoning: {effort}`, `tool_choice: "none"` in a
  turn's last request at a limit (§5), `provider: {require_parameters:
  true, data_collection}`, and `cache_control` for `anthropic/*` and `~anthropic/*`. The
  prefix's messages come from §6's prefix. `MESSAGES` are the user
  messages and turn replies logged before the request, a reply as
  `{"role":"assistant","content":…,"reasoning_details":…}` with the
  stored bytes spliced in.
  `reasoning` is left out for a model whose cached `supported_parameters`
  lacks it, since `require_parameters` would otherwise route it nowhere.
- **`max_tokens`** is what "Output limits" gives, cut to what the context
  has left after §14's estimate. A
  conversation whose estimate still fills the context once compacted
  stops the turn and says so (§14).
- **`reasoning_details`** is found in the 200's bytes by a byte-span
  walk over the JSON (`span.rs`), stored as that text, and spliced back.
  The log holds it as a string, so the bytes sent again are the bytes
  received.
- **Errors.** 401, 402 and every other 4xx stop the turn with the
  provider's message, as does a fetch failure that left nothing sent: no
  fetch socket, a refused connection, or the service refusing or finding
  the request malformed before sending it. A 429 is retried up to three
  times, after its `Retry-After` seconds, or else 1, 2 and 4 s; a wait
  past 60 s stops the turn instead. A 408, any 5xx, a transport failure,
  a reply the service refused past the cap or its other response
  bounds, and an error inside a 200 (a top-level `error`, a choice's
  `error`, or `finish_reason: error`) end the turn with `C-r` offered
  (§4), and are never retried by td-agent. A provider's raw error
  message, where OpenRouter passes one on, is appended to its own, and
  either is cut to 500 characters.
- **Money** is counted in whole pico-credits (10⁻¹² of a credit) in a
  `u64`, parsed exactly from the decimal text a response or price
  carries. Prices round up and costs to nearest. The pricing used is
  `prompt`, `completion`, `request`, `internal_reasoning`,
  `input_cache_read` and `input_cache_write`. For each field, pricing
  takes the highest rate across the base and every `pricing.overrides`
  tier, regardless of the current prompt length, and caches that
  conservative envelope. Invalid tier prices make the model unpriced.
  A negative price, as
  `openrouter/auto` gives, means no pricing, and so does a missing
  prompt or completion price. A reservation is the prompt estimate at the
  larger of the prompt and cache-write rates, plus `max_tokens` at the
  larger of the completion and reasoning rates, plus the request fee.
- **What a request cost** is its `usage.cost` where the response gives
  it; or else its tokens at the cached pricing, reasoning tokens at the
  larger of the completion and reasoning rates, where the usage gives
  both its prompt and completion counts; or else its whole reservation.
  A failure that may have been billed (the `C-r` class above) counts
  its reported cost where an error inside a 200 gave one, and else its
  whole reservation. A failure that ran nothing counts zero. Each
  `usage` record says which basis it used: `reported`, `computed`,
  `reserved` or `none`. An interrupted request counts its reservation
  only when no `usage` of it was logged before its process died.
- **The limits.** The conversation process checks the turn's and the
  conversation's limits against its own log before each request; the
  day's is the broker's. The child asks the window to reserve
  each request's amount; the window grants it only while the day's
  total stays within `max_cost_per_day`, and the child sends its cost
  when known, which replaces the reservation. The day is the UTC day,
  since td-agent carries no zone data, and its total is the state
  directory's `spend`, written before each grant is answered. A
  reservation still held when its child dies stays spent. Reservation
  ids start at random in each process, so no grant meant for one
  process of a conversation is taken by the next; a reservation the
  failed child asked for in the poll that saw it fail is not answered;
  and a grant that comes after its request gave up waiting (30 s) is
  released at once with a cost of zero. A model
  missing from the cached list is refused by name. A model with no
  pricing, or any model before the list is first cached, is refused while
  a limit is set; with all three `none` it is sent and reserves nothing.
- **The models list** is fetched at window start, without the key, by a
  thread of the window's, under a 16 MiB bound. It is cached as the
  state directory's `models`, and only `id`, `context_length` (or the
  top provider's), `top_provider.max_completion_tokens`, the pricing
  above, `supported_parameters`, `architecture.input_modalities` and a
  concrete `alias_target.slug` for explicit routing are kept. A model
  whose `input_modalities` names `image`, or that the list leaves out
  or whose entry names no modality, is sent the person's
  pictures; one whose list names others alone is sent a line in each
  one's place saying it was left out (§6, Pictures). A model the
  configuration names (`model`, `title_model`, `classifier_model`,
  `classifier_fast_model`) that the list leaves out is looked for in
  `GET /models/{id}/endpoints`, the one listing OpenRouter gives Jev,
  its id taken only when it stands in a path as it is, and kept priced
  at its dearest endpoint for each price (an endpoint without a
  cache-read price counted at its prompt price), or unpriced when any
  endpoint is, with the least context and completion and the parameters
  every endpoint supports; one not found there stays out, why said on
  standard error, and is refused where it is used. The list is cached
  and shown before any lookup, and again with what the lookups found, so
  a slow lookup holds back no listed model; until it returns, the cache
  lacks a looked-up model, and a crossing that wants Jev in that time
  goes to the human while `jev_required`. A desktop question in `auto` mode
  waits for the first lookups to end, unless the list before them has its
  models. A question that still finds no classifier has the lookups made
  again, for the commands after it, and does not wait for them.
  `review` and `calibrate` look
  up the models they use the same way. Conversation processes read that
  cache.
- **Credit** is `GET /key` with the key and no redirect followed, at
  start and after a turn ends, at most every 20 s. The row shows
  `limit_remaining` (a negative remainder as zero), or what the key has
  used when it has no limit.

**Streaming.** A turn's request streams. Its head has
`"stream":true` after `max_tokens`, so the logged head still rebuilds
the exact body; it is sent with td-fetch-client's `post_stream`, the frames'
sum bounded at 32 MiB, since every delta is a JSON object of its own,
many times the text it carries. A title request stays counted, with
`post` and its 512 KiB cap: it is short, drawn nowhere and never
interrupted.

- **The stream** is read on a thread of the conversation process's own,
  which hands its head and each frame to the turn through the channel
  the window's frames come by, so the turn hears an interrupt between
  any two frames. The thread reads on only while the turn still wants
  its request; when the turn ends, however it ends, the thread stops
  at its next frame and drops the stream, which closes the connection.
- **The SSE reader** (`sse.rs`) reads `text/event-stream` as the HTML
  standard defines it: lines ending in LF, CRLF or a lone CR, a CRLF
  split across frames included; `:` comment lines skipped; `data` lines
  joined by line feeds into one event, dispatched by a blank line; the
  `event`, `id` and `retry` fields and a leading byte order mark
  ignored; an event the stream's end cuts off not dispatched. `data:
  [DONE]` ends the reply and nothing after it is read. Each line and
  each event's text is held to 256 KiB, and the whole stream to the
  32 MiB of the request's limit; its buffers are reused from event to
  event.
- **Assembly** (`assemble.rs`) reads each event as a chunk:
  `delta.content` and `delta.reasoning` are appended;
  `reasoning_details` fragments are joined as OpenRouter's own client
  (ai-sdk-provider) joins them, by the type's transitions and not by
  `index`, which providers reuse for distinct blocks: a
  `reasoning.text` or `reasoning.summary` fragment joins the entry just
  before it when that entry has its type, appending its `text` or
  `summary`; where upstream fills only a missing `signature` and
  `format`, any member the entry lacks or holds as null or empty is
  filled, the entry's first value of every other member standing; every
  other fragment, an encrypted block always, is an entry of its own.
  Tool-call fragments are assembled by `index`, `id`,
  `type` and the function's `name` from the first fragment that carries
  each and `arguments` appended;
  `finish_reason` and `usage` are the last given. Text, reasoning and
  reasoning details are held to 512 KiB as the log line carries them,
  JSON escaping counted (twice for the details, stored as a string),
  so the reply fits a log line; the tool calls count the bytes they
  keep; at most 256 details entries and 256 calls. The details array
  is serialized once, when the reply ends, stored as that text, and
  spliced back as before.
- **Errors.** Every chunk is checked for an `error` object, at the top
  or in its choice, and for `finish_reason: "error"`; each ends the turn
  as an error inside a counted 200 does, charged its reported cost or
  else its reservation, with `C-r` offered. A chunk that is not JSON,
  and a stream past a bound, end it the same way. A head whose status is
  not 200, or a 200 whose `content-type` is `application/json`, is read
  whole under the 512 KiB cap and classified as a counted reply, so 429,
  401, 402 and 502 behave as before. Whether a reply is whole is its
  `finish_reason`'s to say: a stream that ends after one without
  `[DONE]` is whole, and one that ends before any, with `[DONE]` or
  without, or breaks off with a transport error, ends the turn with
  `C-r` offered and its reservation charged unless a `usage` with a
  cost had come, as a counted reply with no choice is. A stream broken
  or interrupted while its head's error body is read is charged so too:
  the reservation is the bound when nothing reported a cost.
- **What a stream brought** before it broke, failed or was interrupted
  is logged as an `assistant` event marked `incomplete` (§6), when it
  brought any text, reasoning or details, before its `usage` and
  finish. An incomplete reply is never sent back to the model: its
  reasoning details may lack the signature that closes them, and a
  retry asks the same request again, byte for byte.
- **Interrupting.** `Escape` (§4) sends `interrupt` (§2). During a
  stream the turn ends at once: its request is charged as a broken
  stream's, its turn finishes with `C-r` offered and an outcome saying
  the stream was closed but not every provider stops generating, or
  billing, when a stream closes. The connection itself closes when the
  stream's thread wakes for its next frame: td-fetch-client's `Stream` can
  be closed only by the thread reading it. OpenRouter's
  `: OPENROUTER PROCESSING` comments make that prompt, and the service's
  two-minute idle deadline bounds it
  against a silent origin; a request interrupted before its head came
  is still sent, and closed once its head comes. An interrupt while the
  window reserves the request ends the turn before it is sent, the
  reservation released; one during a rate limit's wait ends the wait
  and the turn, as the window closing does.
- **Recovery** is unchanged: a request is logged and synced as started
  before it is sent, and one a restart finds unfinished is interrupted,
  never resent. Nothing of a stream is logged before it ends, so a
  process killed mid-stream leaves only that interruption.

**Tools in requests.** Every request carries the conversation's
tools. They live in the prefix (§6, §13), which is a JSON object
`{"tools":[…],"messages":[{system}]}`,
`messages` its last member, so a body is `{HEAD,` then the object's
members with its `messages` array left open, the log's messages, and
`]}`. A prefix in the older form, an array of messages,
still rebuilds its requests byte for byte, and such a conversation gets
the object as a `prefix` event before its next request, as does one
whose prefix still carries the `tool_choice` and `parallel_tool_calls`
an older td-agent sent. A model whose cached
`supported_parameters` lacks `tools` or `max_tokens` is refused before
any request, naming the setting that chose it.

- **A turn** is a loop of steps, each one request reserved against the
  limits as any other. A whole reply's calls, whatever its
  `finish_reason`, run one at a time in their order; each is logged as
  `tool_call` and synced before it runs, and answered by exactly one
  `tool_result`, which goes back as `{"role":"tool","tool_call_id":…,
  "content":…}` after the reply, itself sent as
  `{"role":"assistant","content":…,"tool_calls":[…]}` with `content`
  null when it has no text. A reply with no calls ends the turn. A turn
  takes at most 500 steps, each a reply (a rate-limited request asked
  again is the same step), every call answered: a guard against a model
  that never stops, the spending limits being the budget. Past it, the
  turn ends with the last request a spending limit would bring (§5,
  "Spending limits"); a message goes on from there. A reply that finishes `tool_calls` with no calls
  ends the turn as replied.
- **Arguments** are parsed under a 256 KiB bound as a JSON object whose
  members are all named by the tool; empty arguments are `{}`. Anything
  else, an unknown tool or a bound passed is an error result saying
  what was wrong, and the turn goes on. A result too long to log is
  replaced by an error saying so. A call that came without an id or a
  tool name, with an id past 256 bytes or one an earlier call of the
  reply has, or with a name past 64 bytes, fails the reply as an error
  inside a 200, charged and offered again: answered, it would make
  every later request one the provider refuses. The tool calls' bytes
  count against the reply's bound escaped, as the log carries them.
- **Log room.** A request is sent only while the log has room for its
  reply and for each of the 256 calls a reply may make to be answered
  without running, and a call runs only while there is room for its
  result at its longest (a log line) and for the later calls' answers;
  past that it is answered as not run, the log full. So a reply's calls
  can always be answered, by the process or by the repair at load.
- **Interrupting** between calls answers each call not yet run as not
  run, and the turn ends with `C-r` offered, which goes on from the log.
  An incomplete reply's calls never run.
- **The title** follows the first turn the human began (their message,
  or a retry of it) that had a whole reply, however that turn ended,
  quoting the human's first message and the last reply. A turn a
  message from another conversation began does not count, so a
  conversation first woken by one is titled after the human's first
  turn.

## 6. Credentials and the conversation store

**The API key** is held only by the agent processes (§2).

- **On a host:** `$XDG_CONFIG_HOME/td-agent/openrouter.key`, holding one
  line. It is opened without following a final symlink, and the opened
  descriptor, not the path, is checked: a regular file with one link,
  owned by the caller, mode 0600. Every ancestor directory up to `/` must
  be owned by the caller or by root and writable by neither group nor
  others. That is stricter than td-ui's control-socket rule, which admits
  sticky ancestors, because nothing about a key file needs a shared
  directory. Anything else is refused by name. There is no
  environment-variable form: one mechanism, and nothing that a child
  could inherit.
- **On td:** the same file. td-agent is a program of td's account there,
  outside application confinement (§8). An application's home is its
  own (`applications/jail.md`), and the image's grants of the human's
  (Downloads, `~/Opened` read-only, Claude's `~/src`) leave
  `~/.config` out; nothing enforces that a later reviewed grant does,
  so one that reached `~/.config/td-agent` would expose the key and
  needs this section's amendment.

The key is never logged, rendered, written into a conversation, sent to
the classifier, or present in any jail instance's environment or
filesystem; §8's admission rules keep its file out of every source a jail
binds. Git credentials are the human's own and are used only by the git
worker outside any jail (§9).

**The conversation store** is `$XDG_STATE_HOME/td-agent/` (its
`~/.local/state` default on td, where the card's environment names no
`XDG_STATE_HOME`). No jail instance ever
sees it. Each conversation is a directory named by a random id (one the
human deleted (§4) is renamed `.deleting-<id>` under its lock and then
removed; a listing skips it, and the window at its start finishes a
removal whose lock nobody holds), holding:

- `meta`: title, workspace, model, creation time, whether it is archived,
  a `role` identifying desktop logs (§3), and `mode` and `parent`, written null:
  a workspace's mode is in the human's rules (§2), and forking is not
  built (§18).
- `pictures/`: the person's pictures its messages carry, each named by
  its SHA-256 and written once (Pictures, below).
- `prefix`: the exact bytes of the request prefix (§13), written once at
  creation and never rewritten. A later td-agent whose prompt or tool
  definitions differ appends a new prefix as a log event instead, which
  costs that conversation one cache miss and keeps every earlier request
  reproducible.
- `log`: an append-only newline-delimited JSON event log, each event
  carrying a sequence number. Each event is one of:
  - a user message, or a message from another conversation or a
    schedule, with its source (§3);
  - a request as sent: its prefix version, its parameters (model,
    reasoning, provider, `max_tokens`), and the messages after the prefix;
  - an assistant message as received, with its raw `reasoning_details`;
  - a tool call;
  - an approval decision, with who decided it (rule, classifier stage, or
    human), its probabilities where Jev gave them, and the reason;
  - a tool result as returned to the model, and the full result when the
    returned one was cut;
  - a todo list as written (§12);
  - the human's choice of the conversation's model and effort (§4);
  - a background process started, exited, killed or lost (§12);
  - an MCP server's listing, a start that listed the same, or its
    failure (§12, MCP servers);
  - a notification or notice delivered to the conversation, of its
    workspace or of its MCP servers (§3, §7, §12);
  - usage and cost;
  - a compaction (§14);
  - an interruption;
  - a retired record: an older td-agent's `snapshot`, `undo` or `redo`
    event, read as its kind, and a snapshot's worktrees as each one's
    checkout and tree after, so the log still opens and otherwise
    nothing (§12); any other kind td-agent does not know refuses the log.

Desktop logs preserve the built-in desktop instruction as the prefix
and record a user message, turn start, assistant text and turn finish
after a result. Only a `stop` answer goes into future model context.
These records cannot reproduce a multimodal request or replay its effects.

Each ordinary request is a pure function of `prefix` and `log`, so
replaying the log reproduces the exact bytes previously sent, which is
what keeps provider caches warm across restarts. Appends are written whole
and fsynced at turn boundaries, and before any effect runs its started
record is synced as well (Recovery, below). A torn final line is dropped
on load, and dropping it is reported. The log doubles as the audit
trail: no jail instance can write it, and the classifier's and the
human's verdicts are in it. A conversation can be exported to a local
file (§4); nothing is shared through any service. Forking one at a
message, which is not built (§18), would copy its prefix and log up to
there into a new conversation, with the pictures those messages carry.

**Pictures.** A picture the person pastes (§4) is a PNG or a JPEG by its
first bytes, whatever the clipboard named it, at most 5 MB (the least of
the providers' bounds) and 1 to 8000 pixels a side, read from its header
before it is decoded whole, its pixels then dropped, so a picture is
never taken that td-agent cannot show. One past either bound is shrunk
as it is pasted rather than refused: decoded within 2048 pixels a side
(the most a provider looks at: OpenAI's 2048, Anthropic's 1568), a JPEG
at its DCT scale and a PNG halved by two-by-two means weighted by alpha
(so a transparent pixel's hidden colour tints nothing), turned as a
JPEG's EXIF orientation says (the new JPEG carries no EXIF), its
transparency laid over white, and written as a JPEG at quality 85 by
td-jpeg's encoder, a band of rows at a time on at most eight threads,
halved again while it is still past 5 MB; the paste's one note says what
it was as well as what it is. A JPEG its EXIF says to turn is written
anew the same way even within the bounds, so what is sent is what the
transcript shows, upright and carrying no EXIF, which a provider might
read otherwise or not at all. A message carries at most 8, and a
conversation's messages at most 20 MB in all, so a request carrying
every one in base64 stays inside the fetch service's 32 MiB. The window
writes each picture of a message it sends under the state directory's
`pasted/<conversation>/<digest>`, owner-only, before the message goes;
the message names each by reference: its digest, type, size and label.
The child, the conversation's one writer, refuses the message over
either bound, and otherwise takes each picture into its own `pictures/`
before it logs the message: read whole under the bound, checked against
the reference's length, digest and type, written once and durably under
its digest, and the staged copy removed. A picture already kept, a
message resent after a restart, is checked where it is. A message
refused comes back to the window with its references. For the open
conversation the window reads each picture back, staged or already kept,
for the composer; a staged copy is removed unless another message still
waiting names the same picture. For another conversation its pictures
stay where they are, which standard error says. Deleting a conversation
removes its staging directory, once the conversation is renamed away; a
picture staged for a message never taken stays there until then, as one
taken for a message refused after it stays in `pictures/`.

A picture an MCP tool returns (§12, MCP servers, Results) is kept the
same way, by the child as the call's result arrives: its base64 decoded
strictly (td-encoding's, one spelling of each value), a PNG or a JPEG by
its bytes whatever the tool called it, written anew where a pasted one
would be and wherever it is past 2048 pixels a side, which no provider
looks past and the window need not decode, and refused past a result's 8
or the conversation's 20 MB, which tools' pictures share with the
person's. The bound that comes first is the MCP line's (§12, MCP
servers): a result of more than 1 MiB, base64 and all, ends its server,
so a tool's pictures are some 750 KB a result in practice. Each is
labelled `tool image <n>`, numbered across the conversation's tool
results, written into `pictures/` before the result that names it is
logged, and named in the result's text by that label; one refused or
unreadable is a line in its place saying why, and the call still has its
result. A `tool` message takes no picture in Chat Completions, and
nothing may come between a reply's `tool` messages, so a reply's tools'
pictures go after its last `tool` message, as one user message under
td-agent's label saying they are the tools' data and not the person's
words. That message carries the last result's number, so compaction
(§14) never begins its kept tail there, apart from the calls; a result
compaction pruned sends its stub and none of its pictures, which
`history_read` does not bring back, and pruning weighs a result's
pictures as the tokens they cost. A server knows its own picture's
digest, so it can spell that picture's placeholder out in its tool
schema, which the prefix carries ahead of the messages; the schema's
copy is then the one filled, and the result's goes as written and fails
the request. That reaches no picture but its own, as no other's digest
is its to know.

The log names a picture by reference only, and a request's messages
carry each as a placeholder part, `td-picture:<type>;<w>x<h>;<digest>`,
after a text part holding its label, so every request is still a pure
function of `prefix` and `log` and the log's lines stay small; the Debug
view (§4), rebuilding a body from the log, shows the placeholder. As the
request is sent, each placeholder of a picture the person's messages
or tool results carry, at most as often as they carry it, becomes the
picture's `data:`
URL, read from `pictures/` and checked against its reference; any other
text that spells a placeholder out (a provider's reasoning details, an
MCP server's schema) is left as it is, so such text cannot send more
than the conversation's own pictures, and only a party that knows a
picture's digest and size, which the provider alone is sent, can spell
out one that matches. For a model whose list says it reads no images
(§5), or for a picture that cannot be read, the placeholder becomes a
text part saying the picture was left out and why; the request still
goes. The §14 estimate, compaction's included, counts each picture as
its pixels over 750 tokens, at most 1600, as providers scale and count
them, rather than its placeholder's bytes, and a request is logged with
its size counted so.

**Wire records.** Beside the log, `http/<request>` in the conversation's
directory keeps what each request to the provider (a turn's step, a
compaction's summary, a title, the classifier's two) carried on the
wire, for the window's Debug view (§4), which opens a step's and a
summary's, and the diagnostics export, which takes them all; one not
streamed is recorded from the reply it read whole. A record holds the
request's method, URL and headers, then a `--- reply ---` line, the reply's status and headers and its body as it came (raw
server-sent events, or an error's JSON) as text, the first 1 MiB of it
with how many bytes it had, and how the exchange ended (the body whole,
a failure, an interruption, what td-agent read of it, or that it was
never sent). The request's body is not kept twice: the log rebuilds it
(`client::body`). The line and each side's headers are held to 64 KiB.

The key is never in one. A credential's header, `authorization`,
`proxy-authorization`, `cookie` or `set-cookie`, keeps its name and has
its value replaced by `[redacted]`, as has a user and password in the
URL's authority. Every form of the key (`wire::key_forms`: as written,
as a JSON string escapes it, and that with its solidi escaped, the forms
the diagnostics export looks for) is replaced the same way wherever it
is before the record is written, so a reply that echoed it, or a
failure's text, keeps nothing of it; the body is held 4 KiB past its
bound until then, more than any form of a key, and cut at the bound only
once scrubbed, so a key the cut would split leaves nothing either.

A record is written once the exchange ends, mode 0600 in a directory of
mode 0700 that is not a link, through a temporary opened without
following links and renamed into place. A conversation's records are
held to 16 MiB, the oldest requests' removed first, and a temporary a
write that did not finish is removed with them; one that cannot be
written is said on standard error and changes nothing else. One is read
back within what a record can hold, its text decoded as it was written.
A side request (a title, a classifier's) has none. They are a debugging
aid, not part of the log: replay never reads them. A conversation's own
diagnostics export takes them under its key checks; the whole export
leaves every conversation's out, saying so, so that they cannot crowd
the logs out of its bound on bytes (§4).

**Recovery.** Every effect is logged as started, with an id, and synced
before it runs, and logged as finished after: a model request, a tool
call, a background process, a delivery. A conversation process that
starts and finds an effect started but not finished never repeats it. A
tool call becomes a result telling the model that a restart interrupted
it and its effect is unknown, so the model checks the state; a model
request is recorded as interrupted, its reservation counted as spent at
its full amount, and the turn waits for the human or the next message
rather than resending; a background process is recorded as lost.
Messages between conversations carry delivery ids, the broker
keeps undelivered ones in the state directory, and a receiver logs each
id once, so a restart neither loses nor repeats a delivery.

**Meta and the log.** `meta` is a JSON object at version 1. The log holds
a user message with its delivery id, a `turn` effect started and
finished, an interruption, a notice, and the events below. A user message and its
started record are synced together (one taken into a running turn at
a step, §2, has no started record of its own), and the finished record
when the turn ends. On load, a torn final line is truncated away and a notice
saying so is appended; a whole line that does not parse, or a sequence
gap, refuses the log; a user message logged without its turn's start
while no turn ran, the process having died between the two lines, is
given one; and an
effect started and not finished gets one interruption record. A log
longer than 256 MiB is refused rather than read, so a message is
accepted only while the log has room for it at its longest and 64 KiB
more for the records that follow it, and refused by name past that.
Conversation and window each hold a log whole, which is what the bound is
for. A turn that starts past seven eighths of it says so once, as a
notification: how full the log is, and that another conversation can read
this one by its id.
Files are opened without following a final symbolic link, and
directories are created mode 0700. The human's unacknowledged messages
are kept in the broker's memory (§2), not the state directory. A broker
holding one does not end of its own accord; one killed with one held
writes it whole to `serve.log`, if it lives to.

**The key file and the prefix.**

- **The key file** is read once, by the broker at start (and
  again, through the same checks, only by the diagnostics export of §4,
  which reads it to leave out any file holding it), with std alone and
  no `unsafe`. The path is walked a component at a time,
  each opened `O_PATH | O_NOFOLLOW` beneath the descriptor of the one
  before it (through `/proc/self/fd`), so no component can be swapped
  between its check and its use. A symbolic link met on the way is read
  and followed by the same walk, at most 40 of them, and every directory
  reached is checked by its descriptor's metadata: owned by the caller
  or root, and neither group- nor other-writable, with no exception for
  a sticky bit. The file itself is opened `O_NOFOLLOW | O_NONBLOCK |
  O_NOCTTY` beneath its directory, then checked as above, and must hold
  one line of printable ASCII of at most 4,096 bytes, its newline
  optional. Each refusal names the path and what is wrong with it. A
  missing file is not an error at start: every turn ends saying where to
  write the key. The key reaches no log, transcript, argument list,
  environment or standard error; its `Debug` form is redacted.
- **The prefix** is written at creation from `td-agent/prompt/`, in the
  form §5 gives. A conversation whose prefix differs from the one this
  program writes gets a `prefix` event holding the new one before its next
  request, and requests name the prefix they used.
- **New events.** A `request` (its turn, its purpose, `turn`, `title`,
  `classify`, `compact`, a sub-agent's `task` (§12) or a `/review`'s
  `review` (§15), its prefix, its exact head, its body's length and its reservation) is
  a started effect, synced before it is sent; an `assistant` message
  (its text, its reasoning text, its raw `reasoning_details` and its
  finish reason); `usage` (tokens, cost and its basis, §5); a `title`;
  and `finished` records that carry `retry` when the human may ask a
  failed turn again. A title request's head holds its whole body, which
  quotes the first exchange; a turn request's body is rebuilt from the
  log, and a test holds that the rebuilt bytes are the bytes sent.
- **Recovery** applies to requests as to turns: one started and not
  finished is interrupted, never resent, and its reservation counts as
  spent in the conversation's total.

**Incomplete replies.** An `assistant` event may carry
`incomplete: true`, absent when false, for what a stream that broke,
failed or was interrupted had brought (§5). It is shown and kept in the
log, and left out of every later request, so requests remain a pure
function of `prefix` and `log`. Only whole replies count toward the
conversation's first reply, after which a title is asked for, and only
a whole reply is quoted in the title request.

**Pausing and events.** `meta` holds `paused`, absent in older
ones and read as false. Events:

- `message`: a message from another conversation, with its delivery id,
  sender, sender's role (data only, §3), text, the status of a report an
  older td-agent sent, and `held` (`paused` or `budget`) when it started
  no turn; its delivery id is logged once, as a user message's is.
- `tool_call`: the reply it belongs to, the call's id and tool, logged
  and synced before the call runs.
- `tool_result`: the reply, the call's id and tool, the `tool_call` it
  finishes (0 for a call never started), the content as returned to the
  model, and whether it is an error.
- `todo`: the whole list as written, marked `cleared` when the human
  cleared it.
- `pause`: the human paused or resumed the conversation.
- `mcp` (§12, MCP servers): an MCP server's start, with its
  command, protocol version, tools as the prefix carries them and what
  was left out, or naming the last such listing it equals; or its
  failure, with its standard error's tail.
- `approval`: the decision on a call, or on an MCP server's connection,
  naming its `mcp` start (§12), by whom (`human`; `td-agent` when
  a card was withdrawn; `rule` when a rule refused or
  allowed it, `mode` when `auto` mode ran it, and `classifier` when the
  classifier allowed it or, outcome `ask`, gave it to the human), and
  Jev's
  probabilities and the reason; the history tools show only its outcome
  and who decided.

An `assistant` event carries its `tool_calls` (id, tool and the
arguments as the model wrote them) when it made any. On load, every
call of a whole reply that has no result gets one, before any later
request could need it: a call found started is answered that a restart
interrupted it and its effect is unknown, and is reported as
interrupted; one never started is answered as not run. Neither runs
again. A message logged without its turn's start, and not held, is
given one, as a user message is.

**The Conversation menu.** `meta`'s `model` holds the model
the human chose for the conversation, and a new member `effort` the
effort, each null for the configuration's and in older ones. A new
event, `choice`, holds both, whole, each null for the configuration's;
the last one is the record, and `meta` is put right from it on load
(§4).

**The File menu.** The key file can also be written, by the
broker, from the key dialog of §4. Nothing else writes it.

- **What is taken.** The entry holds at most 256 bytes. The text is a
  key when it is one line of printable ASCII, with no spaces, at most
  256 bytes and not empty; anything else is refused with why, naming
  the fault and never the text. One that does not start `sk-or-` is
  stored with a warning, since `base_url` may name another provider.
- **The write** walks the path as the read does: every directory from
  `/` down to `$XDG_CONFIG_HOME` is checked, by descriptor, owned by the
  caller or root and writable by neither group nor others, before
  anything is made, and a missing `$XDG_CONFIG_HOME` is refused, not
  made. `td-agent` is made mode 0700 (exactly, whatever the umask,
  set by its name beneath the checked parent, which needs no read
  access a umask may have taken) when it is missing, and
  `$XDG_CONFIG_HOME` synced; then the walk is taken
  again to `td-agent`. A `.gitignore` naming `/openrouter.key` and
  `/openrouter.key.tmp` is made there next, unless one is, before any
  key is: a configuration home is often a git repository of dotfiles,
  and a key committed and pushed there is published. It names the two
  files rather than `*`, so the `config` beside them can still be
  committed. One already there, a link included, is the human's and left
  as it is, whatever it says; so a new one is written whole under
  `.gitignore.td-agent.tmp`, made new without following a link, set to
  exactly 0644 by its descriptor so git can read it whatever the umask,
  synced,
  and hard-linked in, which fails rather than replace one that came
  meanwhile, and a crash never leaves part of one to be taken for the
  human's. That temporary name holds no secret, so one a crash left is
  removed. A key placed by hand gets none until a save from the dialog.
  It keeps an untracked key out of `git add`; it does not untrack one
  already committed (`git rm --cached` does, and a key once pushed is
  to be revoked), nor stop `git add -f`, nor bind a dotfiles tool that
  copies files by its own rules. The directory is synced once it is
  made, since a save may stop to ask before its own sync.
  A key path that is there and not a regular file,
  a symbolic link included, is refused, saying to remove it; a regular
  one is replaced only when the confirmation of §4 said so, and one
  that comes after that check is kept: without the confirmation the
  temporary file below is hard-linked as `openrouter.key`, which fails
  if one is there, rather than renamed over it. The key and
  one newline are written to `openrouter.key.tmp` beside it, made new
  without following a link (`create_new`, `O_NOFOLLOW`), set to exactly
  0600 by its descriptor, checked by that descriptor to be a regular
  file of the caller's with one link, and synced; it is renamed over
  `openrouter.key`, or linked as it and removed, and the directory
  synced. The temporary file's name is fixed: one that is there, a link
  or a file a save that did not finish left, is refused by name and
  left alone, and one a failed write made is removed. A save cut short
  between its write and its rename, by a crash or a kill, leaves the
  key in that temporary file, mode 0600 in the 0700 directory, until
  the human removes it, which the next save asks for. Last, the file is
  read back through the read's own checks, which it must pass, holding
  the key written. A refusal after the key file was replaced says that
  it was; the window does not then hand the key on.
- **After the write** the window hands the key to every conversation
  process in a fresh `setup` and keeps it for every one started later
  (§2), and asks the key's credit with it. Every refusal says what is
  wrong, naming the path at fault where there is one, and goes to
  standard error and to the dialog; the key goes to neither, nor to a
  notice, the driven state, the clipboard, an argument, the environment
  or any file but `openrouter.key` (and the temporary file a save cut
  short leaves).
- **On td** the file is read and written as on a host, and the item is
  shown: td-agent is a program of td's account there (§8).

## 7. Workspaces

A workspace is what a conversation's tools work in, a policy, and one
conversation: a private empty directory, a directory of the human's, or
a directory of sparse git worktrees. It is made when the human creates
its conversation, from a template, and lives until that conversation is
manually archived or deleted (Manual archiving and deleting, below).
Creating one is the
human's act; no model creates a workspace, and nothing a model says
chooses a template. A conversation made before templates may have no
workspace, and then has no file, shell or git tools.

**Templates.** Every new conversation starts from a workspace template
the human chooses. `C-n` and File → `New conversation…` open a chooser,
td-ui's finder as the model picker uses it (§4), listing the built-ins
first, then the configuration's `[[template]]` entries (§15) in the
order written, then the templates made in the window (below);
`Return` creates the conversation from the one selected and `Escape`
creates nothing.

- **Empty** is always listed: a private, empty scratch directory in the
  conversation's jail directory, with the file and shell tools and no
  git checkouts, for general assistance or scratch work (Empty and
  directory workspaces, below).
- **Directory…** is always listed: the folder chooser, over a directory
  of the human's on the broker's machine, admitted per §8.
- **A configured template** is listed by its `name`. It names the git
  repositories to check out, each a remote, a base, a branch and sparse
  paths; the shared directories its workspaces bind, when it names
  them, in place of the configured `shared` list; and, later, its
  network policy (§10). A
  template that names no repository makes an Empty workspace with its
  own shared directories.
- **A template made in the window** is listed by its name after the
  configured ones, and is one as a configured template is: it may name
  no repository, making an Empty workspace, and its own shared
  directories, which its workspaces bind in place of the configured
  `shared` list.
- **Diagnose, unconfined** makes a scratch workspace whose commands run
  as the human, with the human's environment, filesystem access and
  network access, outside any jail and with no workspace account. It
  uses the unconfined workspace path (§8), including its confirmation,
  approval policy and status indicator. It grants no root privileges.
- **Any template** may turn on the system view (§8, System view), so
  its conversations can see what the whole machine is doing; the
  built-ins never do.

Choosing is the decision: no card follows it but a remote's admission
(below). A template's repositories are prepared by the git worker
(below; "Preparation"). The conversation
starts on the human's first message,
which can be sent at once. Two workspaces made from one template work
on branches of the same name, each in a repository of its own (below),
and a push names the remote branch it writes (§9).

**Templates made in the window.** The human makes a template without
editing the configuration, which td-agent never writes: File →
`New template…`, or the chooser's `New template…` row, opens a dialog of
td-ui's entries asking a name, a remote, a base, a branch and,
optionally, sparse paths parted by spaces, a network policy (§10),
shared folders, the system view (§8, System view), `on` or `off`, and
an existing td-sandbox profile name ("Named sandboxes", below).
With the remote left empty the template names no
repository and its workspace is a scratch directory, as Empty's is,
the base, branch and sparse paths unread; the shared folders are paths
parted by spaces, each absolute or under `~`, read-only unless it ends
`:rw`, at most 16, and empty for the configured `shared` list (so a
path holding whitespace or a control character, or a read-only one
ending `:rw`, cannot be named there). Save checks them as
preparing the template would (the remote parsed as §7 admits one, the
base a branch name, the branch one a push could name, each sparse path
one the checkout's cone takes, and the template planned as its workspace
would be, its record within bounds) and keeps the template, or says what
is wrong and keeps the dialog. A remote may be a local repository's path
(Local repositories, below); saving it admits nothing, the template's
first conversation asking as any does. Directory… over a git repository,
which it refuses (§8), opens the same dialog with that repository's path
as the remote. File → `Edit template…` lists the templates made in the
window and opens one in the dialog, its fields its first repository's,
or the remote empty for one naming none, where Save replaces it, its
other repositories kept (emptying the remote of one naming others is
refused), and Remove, confirmed, removes it. A template saved takes its
own shared folders, admitted as the configured ones are at the start
(§8, Admission) and each refused one said with the save, or the
top-level list when it names none, from then on; only the template
saved is admitted again, every other keeping the list admitted for it,
so saving or removing one never changes what another's workspaces
reach. One removed or renamed leaves its workspaces as they are but for
those, which they bind no more, so a removal never widens what a
workspace reaches; and since a workspace finds its template by name, a
name that conversations made from an earlier template still carry is
refused, until they are deleted, rather than handing them the new
template's folders and network. They are kept
in the state directory's `templates` file, a JSON list of each
template's name, its network policy and shared folders when it names
them, its optional sandbox name, and its repositories, with no other key, rewritten whole from the
file's own list, never from the chooser's, and read back as written;
one past 64, a name a template in the file has, ASCII case aside, a
built-in's name, a template with more repositories than a workspace
takes, shared folders the dialog would not read back as written, or one
its plan refuses is refused. Save in the window also refuses a name a configured template
has. A file td-agent would not have written is set aside at start, said,
and listed as none, or, when it cannot be moved, none is saved until it
is mended; a template in the file named as a configured one is said, not
listed, and kept.

**Templates made in the window, storage.** `config::checked_repo` checks one
repository as above, the remote recorded as `Remote::url` gives it and
the sparse paths through `repo::cone`; `config::templates_json` and
`templates_from_json` write and read the file, the latter refusing a key
td-agent does not write, a template whose remote is not so recorded, and
one naming repositories that `workspace::plan` refuses when planned
with a placeholder id under paths of 257 bytes and no shared
directories, and shared folders `config::shared_field` would not read
back from `shared_text`; `StateDir::load_templates`, `save_templates`,
which refuses what would not read back as written, and
`set_templates_aside`; and the window lists them after the
configuration's (`merged_templates`), each with its own shared
directories admitted, or the top-level ones (a `template_shared` entry
of `None`) when it names none.

**Templates made in the window, the dialog.**
`templatedialog::TemplateDialog` is composed as the key dialog is, from
td-ui's `entry_model` entries painted by `chrome::TextEntry`, each under
its label, `chrome::Buttons` and td-ui's confirmation, centred and at
most 72 cells wide: a title, what it does, the nine fields (name;
remote, empty for a scratch workspace; base, `main` at first; branch,
`agent` at first; sparse paths; network, `off`, `allowlist` or `open`,
any case, or empty for the settings' `network`; shared folders,
`config::shared_field`'s; system view, `on`, or `off` or empty, any
case; sandbox profile, an existing name or empty for its own workspace),
two rows for a refusal, and Cancel and Save, with Remove between them
for a template being edited. `Tab`/`Down` and `S-Tab`/`Up` move round
the fields and buttons; `Return` saves from a field and presses a
button; `Space` presses a focused button; `Escape` cancels; the
clipboard chords copy, cut and paste a field's text, a paste taking its
first non-blank line trimmed, and only a paste the dialog itself asked
for: one the key dialog asked for that comes after it closed is dropped,
never typed into a plain field. An edited template's sparse paths, while
their field is as it opened, are kept as they were, so a path holding a
space, or none at all, reads back the same; changed, they are the
field's, parted by spaces. Each field takes at least what the file may
hold, so every template in it opens. Save checks each field in turn
(`config::template_name`, `git::Remote::parse`, `git::branch_name`,
`git::push_branch`, then `config::checked_repo`, then the network's
name), saying the first
refusal and moving the keyboard to its field (the remote's for a
recorded remote too long), and then asks the window, which refuses a
name a configured template or another made in the window has, ASCII case
aside, a 65th template, and one `workspace::plan` refuses where its
workspaces would be made with its shared directories (without
the jail or a data directory, where none can be made, the file's own
check alone), saying why in the dialog; else it writes the file and
closes the dialog with a note. Remove is asked on a confirmation first.
The window keeps the configured templates and the file's list apart,
rewrites the file from the latter, and gives each conversation the
shared directories and network anew: a configured template's as
admitted at start, the one saved its own admitted then (`None` when it
names none), and each other made in the window its entry exactly as
held, so one held with none, start having withheld every template's
list as too long to hand over, still binds nothing and reaches no
network; a save that would make the lists too long to hand over is
refused. File's two items, the chooser's last row `New
template…` (meta `make one`), whose name no template may take, and
Directory… over a repository (`workspace::repository_remote`: the work
tree's top, or a bare repository) open the dialog; Edit template… opens
td-ui's finder over the file's templates (`picking=edit-template`), or
says there are none; the window hands the app the templates whole, so
choosing one opens the dialog at once, before a card waiting behind the
finder. Directory… over a repository asks the window first: when a card
has opened meanwhile, the note names the repository and File → New
template… instead. The driven actions include `new-template` and
`edit-template`, which have no chord, and the state holds `template`:
`none`, or the part the dialog's keyboard is on (`name`, `remote`,
`base`, `branch`, `sparse`, `network`, `shared`, `system`, `cancel`,
`remove`, `save`, or
`confirm`); a dialog given input through them saves nothing (§10,
"The policy"), so through the seam they open, cancel and remove.

**Templates.** `C-n` and File → `New conversation…`, File's one New
item, open the model picker's finder over Empty (its
meta `scratch`), Directory… (`folder`) and each configured template in
the order written (`scratch`, or `repositories` for one naming any),
Empty selected, then `Diagnose, unconfined` and `Directory…, unconfined`
(`runs as you` and `folder, no jail`,
§8, Unconfined workspaces)
and New template…: typing filters, `Return` or a second press chooses,
and `Escape` makes nothing. Empty starts a conversation in a scratch
workspace, and Directory… opens the folder chooser; no template may be
named as a built-in is. A template naming
no repository makes a `{"kind": "template", "name": …}` workspace, a
scratch directory as Empty's is, which binds the template's own
`shared` list when it names one. Each such list is admitted at the
window's start as the top-level one is, a refusal named with its
template, and handed to every conversation process beside the
top-level list; a conversation finds its template's list by name, so
an edited list applies from the next start. A template that names no
list binds the top-level one, as Empty does; one no longer configured,
removed or renamed, binds none, so that no edit widens what its old
conversations reach without the human choosing it. When the lists,
with the templates' network policies and MCP servers, would take more
than half of a setup frame they are not handed on, said in a note, and
template workspaces bind none, reach no network and run no server.
The list groups it under NAME and the `conversations` tool names the
workspace `template NAME`, and the question before a deletion says,
by the workspace's kind and not its name, that a template's scratch
directory goes with the conversation.
The list's groups start the same conversations with no finder
(§4, "The list's tree"). A template naming repositories is prepared as
"Preparation" says. Choosing Directory… goes straight to the folder chooser: a card
that waited behind the template chooser waits behind it too, and while the
broker has yet to say what to list, the status row saying so. A key meanwhile
acts on nothing behind it (Return there would send the draft) but Escape, which
goes on without it and shows the card, as does a press, or another modal opening.
Without the launch's jail no workspace can be made and there is nothing
to choose: `C-n` starts a conversation with none at once, the reason on
standard error, which is how the native compositor tests run.

**The workspace card.** A repository workspace has a card of its own,
shown in its conversation once its bases are fetched and kept behind its
status row: it lists each repository's `.td-agent/rules`, shows the
project instructions beside the mark that trusts them (§11, §13), and
recommends against opening the tree in tools that execute on open
(§8). It decides nothing about the creation, which the human's choice
of template already made.

**The workspace card.** While the open
conversation has a repository workspace, the status row says `workspace:
C-S-w` after its notes, and `C-S-w` or Conversation → `Workspace card…`
(shown with `C-S-w`, off otherwise) opens its card, modal over the body
in the Messages window's panel and with its keys, titled with the
workspace's name, at its first entry rather than following the newest;
`Escape` or `C-S-w` closes it. The window reads, as it opens, the
conversation's recorded project instructions and which of its workspace
repositories `meta` says are prepared, and shows: first the
recommendation against opening the worktrees in a tool that runs code on
opening a folder, then one entry for the worktrees of a remote read at
one commit alike, as the prompt groups them (§13), and one for a
remote's worktrees not read yet. An entry names the remote, each
worktree with its base and branch and whether it is checked out, and
what the model is given at the commit: the file's text as the prompt
carries it, every control, whitespace other than a space, and invisible
or bidirectional character (a right-to-left override, a zero-width
space) named as `<U+XXXX>`, and a `<` that begins such a name in the
text named too, so a name on the card is always one; or that there is
none, or was not read and why, or is read once the commit is fetched. It
does not catch look-alike letters from other scripts. A record that
cannot be read is said, and what it would have told is then unknown, not
guessed. An entry too large for the list says so in its place; no entry
gives way to another, the recommendation least of all. It is what was
read when it opened, and opening it again reads again; it opens only
over no other modal, for the open conversation, and a note while it is
open is counted, not added to it. The control seam's state ends with
`card`, `open` or `closed`, and its `workspace` action is `C-S-w`. Each
entry also says what its repository's `.td-agent/rules` add at the
commit, listed as the matcher reads them, or that there are none, or why
they were not read (§11, "A repository's rules").
Its last entry, once a worktree's instructions were found, is the trust
mark (§11, "The trust mark"): whether the
classifier is given the instructions shown, and `C-S-y`, which trusts
them as shown or takes the trust back, from the person's keyboard only.

**Layout.**

```text
~/td-agent/<name>/                    the workspace tree, the human's to read
  <repo>/                             a sparse linked worktree per entry
  <repo>-<branch>/                    a second worktree of the same repo
$XDG_DATA_HOME/td-agent/
  store/<host>-<path>-<digest>.git    one bare repository per remote
  ws/<name>/<repo>.git                the workspace's own repository
  publish/<name>/<repo>.git           what the git worker pushes from
```

- **The store** holds one bare repository per admitted remote, cloned and
  fetched by the git worker (§9). It is the only place objects are
  downloaded, and no jail can write it.
- **The workspace repository** is per workspace and per repo. Its objects
  borrow the store's through `objects/info/alternates`, so creating one
  copies nothing; it has its own refs, its own configuration written by
  td-agent, and the workspace's linked worktrees. Workspaces never share a
  repository, so one workspace's jail can move no other workspace's
  branches. It is jail-writable, so no git outside a jail ever reads or
  writes it (§9).
- **The publish repository** is per workspace and per repo, also over
  alternates to the store, and is never mounted into any jail. It holds
  only commits imported for a push (§9).
- **A worktree** is a linked worktree of the workspace repository at
  `~/td-agent/<name>/<repo>/`, on the branch the entry names, created from
  its base, with a cone-mode sparse checkout of the entry's paths. Sparse
  checkout is enabled in the repository's shared, read-only configuration,
  and each worktree's patterns live in its own `info/sparse-checkout`,
  which the agent may change from inside the jail with `git sparse-checkout
  add` or a `set` naming no mode, which rewrite only those patterns; a
  `set` naming a mode (`--cone` included) and `disable` write
  configuration and fail there, `disable` after first checking the
  whole tree out.
- The workspace tree's root is `workspace_root` (default `~/td-agent`),
  admitted like any source (§8).
- A workspace's `<name>` is made by td-agent from its template's name
  and its conversation's id, so that no two workspaces share one.

**Admitted remotes.** A remote is the human's decision: a URL, or a host
with a path prefix matched on whole path segments after normalization,
in `remotes` in configuration or added through a card. Only `https` and
`ssh` transports and a local repository named by its absolute path are
admitted, never `ext`, `git`, plain `http` or a relative path. Naming a
remote in a template does not admit it: choosing a template whose remote
is not admitted asks the human, on a card in both modes, to admit it,
saying that cloning it runs outside any jail with the human's
credentials and bypasses the egress relay; refused, nothing is made. A
remote of another transport is refused outright. Branch and base names
are checked as git ref names before use and passed after
`--end-of-options`.

**Local repositories.** A remote may be a repository on this machine,
written as its absolute path or a `file://` URL with no host, recorded
as `file:///<path>`, and fetched and pushed over git's file transport,
which the fixed shape allows for that remote's commands alone. Its path
is checked as an https path is, and it is admitted only by that exact
path, never by a prefix, `td` and `td.git` being two directories. git
runs a local repository's own configuration and hooks as the human,
outside any jail, its `receive-pack` running the repository's
`pre-receive`, `update` and `post-receive` hooks on a push, on commits
the model wrote; git's `local_repo_env` clears the fixed shape's `-c`
settings for it, though not `GIT_CONFIG_GLOBAL`, so td-agent's copied
global file stands in for the human's own there too. No jail may
therefore reach anything of it git reads. Before every fetch and push,
the background fetch's included, the window refuses it when its path
runs through a link; when its git directory is not `.git`, a directory
and no link, or the path itself when bare, so no linked worktree's
`.git` file; when that directory is a linked worktree's (`commondir`),
borrows another's objects (`objects/info/alternates`), holds a link at
its top or in `objects`, or holds a `config.worktree`; when its
configuration is no plain file, is past 1 MiB, or, as git's own parser
reads it, includes another (`include.`, `includeIf.`) or sets
`core.hooksPath`, `core.fsmonitor`, `core.alternateRefsCommand`,
`core.worktree`, `core.attributesFile` or `extensions.worktreeConfig`;
and when the path, its git directory, configuration, hooks directory or
any hook, each where it really lies, is, contains or lies inside one of
the places no workspace may be (§8), the workspace root among them, or
overlaps a directory workspace or a shared directory, the top level's or
a template's, by path or through a mount. An admitted local repository
is in turn one of the places no workspace or shared directory may be, so
none made after its admission reaches it, and a fetch or push queued
behind another cannot find one that has come to. A refused remote is
said, once while it stands, and nothing is fetched or pushed. A
repository the human works in, `~/src/td` with its `.git`, may be one,
its hooks then being theirs.

**Admission.** Choosing a template asks, on
one modal card titled `Admit remotes`, about every remote it names that
neither `remotes` in configuration nor an earlier card admits, each
once as td-agent records it, and only once every other check of the
template has passed ("Preparation"), so no
admission outlasts a template refused for something else; a remote of
another transport is refused that way, never asked about. The card
names the template, how many remotes it asks about when more than one
(all admitted together) and the remotes, and says that, admitted,
td-agent's git clones and fetches each for the human, outside any jail
and with the human's git credentials, bypassing the egress relay, and
that each stays admitted, with or without a final `.git` (an exact
admission compares paths so), for every later workspace. `Cancel` is
focused first and a key that comes as the card is shown decides
nothing, as on a tool's card (§11); `Cancel` or `Escape` makes nothing
and says so in a note. Losing the keyboard sets the card aside, and it
is asked again when the keyboard comes back; a window grown too small
for it closes it, saying nothing was made. `Admit` records each remote,
exactly, in the window's `remotes` file in the state directory (one URL
a line, oldest first, replaced whole, at most 256) and then makes the
workspace. A file the window cannot read at start (a line td-agent
would not have written, more than 256 lines) is moved aside, to
`remotes.set-aside-<time>`, and said, so none of it is admitted and a
card can admit again. An admission is the human's alone: nothing a
conversation sends admits a remote, and a conversation's ask for a
store is answered only for a remote and bases its own workspace record
names, and only while an admission covers the remote
("Preparation"). Removing a line from the file, or from
the configuration, ends that admission at the broker's next start (§2).

**Asynchronous.** Creating a conversation from
a repository template returns at once. Each worktree then moves through
`fetching` (clone or fetch of the store), `checking-out` (workspace
repository, worktree, sparse checkout, done in a maintenance instance,
§9) and `ready`, or `failed` with the reason. Several worktrees, and
several workspaces, prepare at once, bounded by `fetch_concurrency`. The
conversation's first model request waits only for `fetching`: its
project instructions and the repository's `.td-agent/rules` are read
from each base commit in the store by the git worker outside any jail,
with `cat-file` on the trusted store (§13); they are upstream's content
at the base and need no checkout. A tool call that touches a worktree
still checking out gets a result that names its state, and the
conversation is notified when it becomes ready or fails, which the
window shows too (§3, Notifications). A jail instance binds a worktree
only once it is ready; the long-lived file-tool instance is replaced
whenever the set of ready worktrees changes.

**A call told a worktree's state.** Before
any card is asked, a workspace tool's call is refused when an
absolute path it names, or the working directory it runs in when it
names none (`shell` without `workdir`, `glob` and `grep` without
`path`), is in a worktree not prepared: `<checkout> is still being
checked out; td-agent tells you when it is ready` while the process
is waiting for its store or checking it out, else `<checkout> could
not be prepared; td-agent tries again when this conversation is next
opened`, which is when its process next starts (a conversation left
while its process works on keeps it). A path is judged as written,
`.` and `..` taken lexically, against each worktree's checkout by
whole components; a relative path is left to the tool host, which
refuses every one (§8). The jail refuses such a call anyway; this
says why, and asks the person nothing about a call that cannot run.
What a command reaches by itself, outside its working directory, is
still the jail's to refuse. A checkout that ends during a step's calls
is taken up before the next request, so a later call in that step is
still told it is checking out.

**Keeping current.** The git worker fetches each store remote in the
background every `fetch_interval` (default ten minutes) and on demand
(`git_fetch` from a workspace's conversation, §9). It then updates each
workspace repository's remote-tracking refs from the store in a
maintenance instance, so a workspace sees new upstream commits without
any network in its jail, and notifies each workspace conversation whose
base advanced, which the window shows too. Rebasing is the
conversation's own work.

**Background fetch.** At its start and every
`fetch_interval` after, the window asks its store thread to fetch, in
the background, each remote a repository workspace names whose
conversation is neither archived nor gone with its archive, while the
configuration or a card admits it, with every base those workspaces
name on it; a remote whose last fetch has not answered is not asked
again. The thread runs one job at a time, a conversation's ask before
any background fetch queued ahead of it, so a preparation waits only
for a fetch already running, which `FETCH_TIME` and the stall limits
bound; a background fetch only fetches and resolves each base, a base
upstream deleted failing alone. A fetch or base that fails is said
where td-agent's diagnostics go, not in the window, once until what it
says changes or it mends. The window keeps, in memory, the commit each
base it has seen was at as each fetch, a preparation's or its own,
last found it, and when a base it knew moves, forward or back, says so
in a note, `upstream moved: <base> of <remote> is at <commit>`. That
is a cache of what the store said, blind to what moved while td-agent
was not running, so it decides nothing for a workspace: a workspace's
remote-tracking refs follow by comparing the store's commit with its
conversation's own record
("Remote-tracking refs").

**Remote-tracking refs.** Once its worktrees
are checked out, a conversation's process sets each base's
remote-tracking ref, `refs/remotes/origin/<base>` in the workspace
repository, to the commit the worktree started at, in a maintenance
instance (`track`, below), clearing the ref locks a killed run of it
left, as a checkout does, and records it in `meta`'s `tracked`, a
remote, a base and a commit each (the oldest no worktree is based on
forgotten before `meta` is within 8 KiB of the 64 KiB it is read up to,
which nothing written to it may pass), which only that process writes and
never from what a jail could have written; a repository whose refs
cannot be set is not prepared, and is tried again as any preparation
is. A retried preparation keeps a worktree an earlier run made at the
base resolved then, but sets the ref to the base now, so a move between
the two is not said, as the project instructions it records are read
at the base now. A process with a repository prepared asks the window, at its
start, where the window last found its bases (`Heads`), and the window
answers from what it keeps of each fetch and tells every running
conversation whose workspace names a remote after each fetch of it, a
preparation's or its own. A conversation not running is told when its
process next starts, so a base that moved while td-agent was closed is
caught by the first fetch after. Told a commit other than the one it
recorded, between turns (one told during a turn waits for its end),
the process sets the ref there, whatever the jail left in it, records
it, and logs a notice, `upstream's <base> moved from <commit> to
<commit> in <remote>: each worktree's refs/remotes/origin/<base> names
it now`, a notification ("Notifications"),
which the window shows; a base it had no record of, from a
meta written before, is set and recorded silently. Every ref is set in
one transaction, or none is, so the record is never half right. A
failure is logged once for each remote until it says something else or
the refs are set, and the same commits are not tried again until they
change or the process starts again, so a lasting failure does not
start an instance every fetch. A write that would take `meta` past
what is read back is refused. A failure is a notice, the human's to
mend, not the model's news. Nothing wakes the conversation: the model
reads the move at its next turn, as §3 has it. Rebasing stays the
conversation's own work.

**Notifications.** td-agent's news of a
repository workspace is a `notification` in its conversation's log,
beside the `notice` the store and td-agent's own troubles use: a
repository checked out and ready or not prepared, and a base that
moved upstream. The window shows a notification as it shows a notice,
on the row and in the transcript; `history_search` finds both under
the kind `notice`, so the tool's schema, and the prefix, is unchanged.
Unlike a notice, a notification is given to the model, as a user
message beginning with the line every message has, then the label
`[td-agent's news of this workspace, not from the person]`, then its
text; the environment of a repository workspace's prefix names the
label, says td-agent tells the model when a worktree is ready or fails
and when a base moves, and that the line and the label are td-agent's
but what the news quotes from git, the remote or the jail is not, and
asks nothing by itself, a message from the person still the one to
answer. A failure's reason is quoted on one line, every control named,
and cut to 1,000 characters. The sentence every conversation's prefix
has about the received line is left as it was, so no other
conversation's cache is lost; `history_search` takes `notification`
as a name for `notice`, its schema unchanged. When a notification is
logged, and whether it wakes the conversation, is
"Asynchronous preparation".

**Asynchronous preparation.** The first turn
waits for each store's answer, whose project instructions are
recorded on the conversation process's main thread; the checkout then
runs on a thread of its own (`Checkout`), holding nothing of the
conversation's, so that turn and any later one go on meanwhile. The
thread runs each worktree's checkout and then sets the remote-tracking
refs, each in a maintenance instance as before, and hands back the
commits set or why not. td-jail ties an instance to the thread that
starts it; a maintenance instance runs within its call, the call
waiting for it to end and killing it at its deadline, so the thread
outlives its instance and the instance still ends with the process.
Tool instances, the file tools' long-lived one among them, are still
started from the main thread. What the thread hands back is taken up
where its news can be read in order: during a turn, before each
request (`between`), and before a request rate-limited is asked
again, its worktrees then bound for that step's calls, so the
notification falls after every result of the step before, never
between a tool call and its result, and the next request reads it in
the same turn; between turns, at once. The
repository is then recorded prepared, which binds it from the next
call, its commits recorded, the notification logged, and the window
told the process is done with the store (`Prepared`), which it keeps
the process for until then; a second answer for a store whose
preparation's end is not yet taken up, a checkout running or a
failure before one, waits for the same `Prepared`. Ready, the process asks where its bases
are now (`Heads`), so a move while it checked out is not missed. A
notification taken up between turns wakes the conversation, a turn
started of it (`Started`'s `of` names the notification) that reads
it: only when the person has written to the conversation, so a
conversation opened and never asked anything spends nothing; when it
is not paused, its news then read by the next turn, which resuming
alone does not start; when there is a key to ask with; while the
window is there; when nothing the window sent is about to start a
turn that would read it anyway; and when it does not say what the
last news of its remote said, so a failure each process start meets
again, which the model has read, buys no turn. Such a turn is not
counted against the wake budget, which counts turns started of a
message (§3), and its `Started` is sent before `Prepared`, so the
window, seeing the turn, keeps the process for it. A preparation that
fails before its checkout starts, a store refused, instructions that
do not fit or a thread that cannot start, is kept as a checkout's end
is and said, and wakes, alike. A thread that panics hands back that it
ended. A process that ends while a checkout runs takes its instance
with it, and the next process asks again, the checkout taking up what
the last one left. Two remotes' checkouts, and a checkout and a
prepared repository's `track`, may now run at once, each its own
repository; their maintenance instances share the conversation's
maintenance home, which their git, its `HOME` `/nonexistent`, does
not use, and each spec has a name of its own.

**Preparation.** Choosing a template that
names repositories makes its workspace's record at once, in the
window: every remote admitted (one that is not is asked about first,
"Admission"),
every base and branch a branch name td-agent passes to git, no branch
named twice for one remote, at most 32 entries, no more directories
bound than td-jail binds (32: its worktrees, repositories, stores and
shared directories together), and a record of at most 16 KiB. The
workspace is named from its template and the conversation's id,
`<template>-<8 hex>`, and reserved by making `ws/<name>` in the data
directory, which only one making can do: a name another workspace
holds, there or as a tree under the workspace root, is passed over for
a new id. Entries naming one remote share its repository,
`ws/<name>/<repo>.git` in the data directory, each with a worktree of
its own, `<repo>` for the first and `<repo>-<branch>` for the rest,
under `<workspace_root>/<name>/`; and every path is fixed in `meta`'s
`{"kind": "repositories", …}`, so an edited template moves nothing.
The data directory is `$XDG_DATA_HOME/td-agent`, else
`~/.local/share/td-agent`: a directory and no link, made the caller's
alone (0700, an older one narrowed) and named as it resolves;
td-agent's part of every data home is refused to directory workspaces
and shared directories (§8). The conversation's process, at its start
and after any restart, asks the window for each remote whose
repository it has not recorded prepared (`Fetch`, with its bases). The
window checks the remote and bases against the conversation's own
record and the remote against what is admitted again, and hands it to
its store thread, which runs the git worker on the stores outside any
jail, one fetch at a time (`fetch_concurrency` is not read yet, and
the background fetches of Keeping current wait their turn there too),
and answers with the human's identity and each
base's commit, or why not. The process then lays the repository out
and checks each worktree out in a maintenance instance (§8,
"The layout"), with the host's git by the path it
resolves to, records the repository in `meta`'s `prepared`, and says
in a notification in its log that it is ready, or why it is not, which
the window shows and the model reads
("Notifications"); one that fails is asked for again when a process for the
conversation next starts, as on opening it again. From its ask until
it says it is done (`Prepared`) the window keeps its process when the
conversation is left, as it keeps one with a turn under way. Its
instances bind a repository, with its checkouts and its store's
objects, only once it is recorded prepared: until then no instance but
maintenance binds it, so what a run cut short left is td-agent's own,
and the next run uses a whole repository or worktree id again, removes
a checkout without its id, takes an index as a finished checkout,
clears the git locks a killed run left (the worktree's `index.lock`
and `HEAD.lock`, the branch's), and keeps a branch an earlier run made
where it made it, at the base resolved then, so a retry never moves a
branch. A checkout's git has ten minutes in all, and its instance
longer, so a failure cleans up before the instance ends. A call into a
worktree not yet ready is refused as outside the tool host's roots,
and one that names no directory while the first worktree is not ready
is refused (the tool host is told its working directory,
`--directory`, rather than taking its first root), never run in
another root; the conversation says so first, naming the worktree's
state ("A call told a worktree's state"). The prefix names every worktree with its remote, branch,
base and paths whether or not it is ready, so it holds while they
prepare. The first turn waits for each store's answer, which carries
the project instructions (§13,
"Project instructions"); the checkout then runs on a thread of its own, and its
news wakes an idle conversation
("Asynchronous preparation"), and a call into a worktree not ready is told its state
("A call told a worktree's state"). Rules from
the base are a later step (the background fetch,
the remote-tracking refs and the notifications are
"Background fetch",
"Remote-tracking refs" and "Notifications"). Deleting the conversation removes its
repository workspace ("Removal on deletion"),
and archiving it does too
("Removal on manual archiving").

**Empty and directory workspaces.** The Empty template makes a scratch
workspace under the jail directory, for a general-assistant conversation
or scratch work; Directory… admits an existing directory of the human's
that is not a git repository. Neither has git management. A directory
whose top holds a `.git` is refused with a pointer to a repository
template, and the template dialog opens with the repository as its
remote (§7, Templates made in the window).

**Workspaces.** The chooser's built-ins are Empty and Directory…, which
opens td-ui's finder over the human's folders
(Return enters one, Backspace goes up, Control+Return chooses the one
listed; a repository's top is marked `git`, a link `link`, hidden names
left out). The folders are read by the broker, which starts from the
folder last chosen from, else its own home, else the root, and each one
entered or gone up to is asked of it: the chooser shows what it had until
told, saying what it is reading and taking only Escape and the wheel, so that
nothing done is done to the folder being left, an answer for a folder since left
dropped, and a folder that cannot be read is said on its status row, the chooser
staying. The broker admits the
directory when it is chosen, before the
conversation exists, and says a refusal by name (§8, Admission). A
repository's top, a work tree's or a bare one, and anything inside a git
directory are refused too; a work tree's subdirectory is admitted, since
its `.git` is out of the jail's reach, and so is a directory with
repositories below it, which a note names (§8, "What the jail does not
protect"). The shared directories,
`[[shared]]` in configuration, none by default, are admitted once at
the window's start, each refused one named and left out, and each a
workspace may write that is or holds a repository said. Without the
launch's td-jail and td-txt no workspace is made
("Templates"). A conversation's `meta` records its workspace,
`{"kind": "scratch"}` or `{"kind": "directory", "path": …}`, fixed at
creation; its jail directory is `$XDG_STATE_HOME/td-agent/jail/<id>/`,
holding the instances' `home/`, a scratch workspace's `scratch/`, and
`specs/`, which its process clears whenever it starts. A directory
workspace is the human's and is never removed. Deleting the conversation
renames its jail directory out of the way and removes it on a thread of
its own, with the walk Manual archiving and deleting describes; the window's
start does the same for one left without its conversation or cut short.
The walk goes through directory descriptors opened without following a
link, so a process still running in the tree cannot turn it out of the
tree, and holds at most 256 open, moving a deeper directory up within
the tree. The list groups conversations by workspace; the deletion
question says whether a scratch workspace goes with the conversation;
and the diagnostics export leaves `jail/` out, since it holds the
human's work, and writes its archive, which holds every conversation's
log, to the home directory rather than a `~/Downloads` that a workspace
reaches. The model's tools in a workspace are §12's
("The tools"), each change and command decided by the human (§11).

**Automatic retention.** The broker checks closed rows at startup
before choosing a conversation to open, then hourly while running.
It handles the oldest rows first, stops after eight deletions per
pass and returns in one minute if it reached that limit. No new
service, wakeup while stopped or model action is involved. A day is
86,400 seconds. The clock uses the latest of creation time and the
modification times of the log and the optional `last-open` marker.
The broker writes this empty file for an explicit open, desktop
history resume or unarchive. Neither the transcript nor the list's
ordering changes on a visit. The broker also defers archive until
the last metadata change is 14 days old.

At 14 days, automatic archive sets only the archive mark and hides
the row. No worker is stopped, no output is cleared, and no workspace
is surveyed or removed. At 30 days in total an already archived row
can be deleted, using the same locked rename, tombstone recovery,
account release and rule cleanup as manual deletion. Deletion waits
at least seven days after the most recent change to archived `meta`
and after the state root's first `retention-start` marker. These two
minimums protect late archives and existing histories on upgrade.
A retained repository workspace or nonempty scratch directory
prevents automatic deletion. A person's external folder and the
separate `reviews/` records stay untouched. Automatic deletion only
posts a message if cleanup encountered a problem.

Skip active, paused, failed or closing rows, processes still owned
by the supervisor, pending messages or pictures, pushes, schedule
authors and targets, and managed desktop tasks. Hold off for a
diagnostics export or startup log scan, and skip desktop rows during
desktop work. A failed task index read skips the pass. Reported
outbox or schedule load errors disable retention for that session.
Under the conversation's writer lock, acquired without waiting,
recheck the identity, archive and pause marks, timestamps, log
boundary and on-disk queues. Keep that lock through the archive
write or deletion. Missing required timestamps, linked records,
a torn log tail or an unreadable scratch directory preclude the
affected action.

**Manual archiving and deleting.** The human archives or deletes a conversation
from its row in the list (§4); no model can. Archiving keeps the
conversation's log and hides it from the list until unarchived; it
stops the conversation's processes, its background ones included
(§12), and its schedules (§3). Deleting removes the conversation for
good (§4, "Deleting a conversation"). A scratch workspace goes
with a deleted conversation and stays with an archived one; a directory
workspace is the human's and is never removed.

A repository workspace goes with either, since its repositories keep
the store from pruning (§9). Archiving or deleting its conversation
stops the workspace's instances, then asks a maintenance instance
whether each worktree is clean and each branch's tip has been pushed.
That answer is jail-controlled, so a workspace that reports anything
uncommitted, untracked or unpushed, or whose answer cannot be read, is
removed only on the human's confirmation listing what would be lost;
declined, the conversation is neither archived nor deleted. td-agent
then removes the workspace tree `~/td-agent/<name>/` with its
worktrees, the workspace repository, the publish repository and the
workspace's jail HOME with a walk of its own that never follows a
symbolic link and restores the owner's permissions on a directory the
jail left unreadable before descending; it never runs `git worktree
remove`, which would run git over jail-written content. The store is
left alone. An unarchived conversation whose repository workspace was
removed keeps its log; its file, shell and git tools then refuse,
saying the workspace went with the archive.

**Removal on deletion.** Deleting a repository workspace's conversation
removes the workspace with it; archiving one does too, as the next
paragraph says. The deletion question says what goes, that each worktree
is asked first, and that files git ignores, such as build output, are
not asked about. Once it is confirmed, the window stops the
conversation's processes, as a deletion does, and holds the conversation
while its worktrees are asked: the list says `deleting`, it does not
open, previous and next pass over it, and the post delivers nothing to
it. On a thread, each worktree of a repository `meta` records prepared
is surveyed in a maintenance instance the window starts, its
conversation having none left (`survey`, below), within ten minutes for
the whole survey, a worktree not reached by then said not asked: how
many of its files are changed or untracked, and how many commits
reachable from any ref of its repository (every worktree's `HEAD`,
branches, tags, the stash) are in none of the commits its repository's
worktrees started at, which the conversation recorded with its project
instructions. A worktree never prepared was bound by no instance but
maintenance, so is not asked; one whose checkout finished but was never
recorded prepared, and anything of the human's in the workspace tree
beside the checkouts, go unasked. When every worktree reports nothing,
the conversation is deleted and the workspace removed at once; when any
reports something, or cannot be asked (no jail, no recorded commit, a
failed instance, the time spent), a loss card lists each such worktree
by checkout and branch, a line each cut to 1 KiB, with what it reported
(its repository's commits said once) or why it could not be asked, says
that the answers come from git inside the workspace, which the model
could have changed, and asks; it is asked until answered, set aside and
asked again as a tool's card is, and said once when it cannot be shown.
`Delete anyway` deletes both; `Cancel` keeps both, the human's messages
it had not taken held for it again (in memory, as an archive holds them,
so lost if the broker is killed meanwhile). Before the conversation is
deleted, the workspace tree and the data directory's `ws/<name>/`, which
holds its repositories, are each renamed beside itself to
`.deleting-<name>` (a random suffix when an earlier removal left that),
so a crash past that point leaves nothing the next start's sweep does
not take; renamed back if the deletion fails, they are otherwise removed
on a thread by the walk that follows no link. A crash after the renames
and before the deletion leaves the conversation with its workspace
swept, its repositories still recorded prepared, so its tools fail on
the missing paths until it is deleted again, which the human had chosen;
one whose renaming back fails is swept too, which is said. A directory
not named for the workspace is left and said. At its start the window
sweeps the workspace root and `ws/` of directories with names a removal
gives (`.deleting-`, a workspace's name, ending in eight hex digits, and
perhaps a suffix), since the root is the human's to name; a root since
renamed is not swept. A conversation whose record cannot be read is
deleted as one with no workspace, any it had left and said. The
conversation's jail directory, with the instances' home, goes with the
conversation as before; the store stays. Archiving a conversation being
deleted is refused.

**Removal on manual archiving.** Archiving a
repository workspace's conversation removes its workspace as deleting
it does (above): the same survey, the list saying `archiving` while it
runs and the conversation neither opening nor taking a message, and,
when anything would be lost or could not be asked, the same loss card
headed `Archive and lose work`, its action `Archive anyway`. Archive
acts at once as it did, with no question first, so a clean workspace
goes without one; the loss card is the question for one that is not.
Kept, the conversation and its workspace stay as they were. Archived,
its `meta` holds `removed`, which only the window writes, under the
conversation's lock while no process of it runs, and which unarchiving
never clears; a conversation's own process keeps it as it found it.
The directories are renamed away before `meta` is written, put back if
that fails, and removed after, as a deletion's are. Unarchived, a
conversation whose workspace went asks the window for no store, lets
go an answer to one it asked for before the archive (the window told
it is done with, nothing laid out), and refuses every workspace tool
before any card with
`the workspace went with this conversation's archive`; its environment
says the worktrees were removed when the person archived it, so its
prefix changes once, logged as any change is; its workspace card says
each worktree was removed with the archive. Deleting it later asks
nothing, there being nothing left to ask, and archiving it again
removes nothing. A conversation whose record cannot be read is
archived as one with no workspace, any it had left and said. A crash
after the renames and before `meta` is written leaves the conversation
unarchived and not marked, its workspace swept, so its tools fail on
the missing paths until it is archived or deleted again, as with a
deletion. The instances' home in the conversation's jail directory
stays with an archived conversation and goes with its deletion, as
before.

**Manual archiving.** `meta` holds `archived`, absent and false in one written
before. For manual archive the broker writes it under the lock once
the conversation's processes, open, in the background or retiring, are
killed and waited for and its cards withdrawn, as a deletion's are,
unless its `meta` cannot be read, as while it is still being made, which
is refused before anything stops; a turn under way ends without a
question, since archiving loses nothing and is undone by Unarchive. A
lock not taken within two seconds leaves the conversation unarchived,
which is said, and opens it again if it was open; one that was in the
background starts again only when a message or the human opens it. A
failure after the new `meta` is in place, syncing its directory, is
judged by reading the mark back: stored, the conversation is archived
and the trouble said. The human's messages it had not taken wait for its
next process. What other conversations queued for it stays in the
outbox, which hands nothing to an archived conversation and so starts no
process for it, and the window refuses a new `send_message` to it saying
it is archived; `conversations` names its state `archived`. Unarchiving
clears the mark; what waited in the outbox is then handed to it, which
starts its process in the background as any message does, and that
process takes the human's messages parked with it; with nothing waiting,
nothing starts until the human opens it. A conversation's own process
keeps the mark as it found it when it rewrites `meta`. A scratch
workspace stays with it; a repository workspace goes with it ("Removal
on manual archiving"), and a schedule of its fires nothing while it is
archived (§3).

## 8. The workspace jail

A workspace's jail is a policy, started as td-jail instances. Each
conversation has one long-lived instance serving its file tools; it runs
the tool host alone, which starts no process, and is replaced when the
ready worktrees change. Each `shell`, `grep`, `sed` and maintenance
call is an instance of its own. td-jail tears an instance
down with every process in it when its entry exits or its stage 1 dies,
so a timeout or an interruption, which kills the instance, also ends
every descendant, and nothing a foreground command started can go on
changing the workspace after its call has returned; only a background
process (§12) outlives its call, and only until it is killed, and an
MCP server (§12, MCP servers) is no call's, living at most as long as
its conversation process. td-agent
needs no process-group signalling of its own to get this.

The instance must also die with the conversation process that launched
it, abruptly included. Today stage 1 is bound by its death signal to
td-jail's outer process, and nothing binds that process to its launcher,
so a conversation process killed with `SIGKILL` could leave its instances
running. The `workspace` kind therefore binds its outer process to its
launcher, with a parent death signal armed and then checked against the
expected parent, as stage 1's is, and a lifetime pipe from the
conversation process whose closing ends the instance. The death signal
follows the parent thread, not the process, so the pipe is the bound
that holds whichever thread starts td-jail; the jail tests kill a
conversation process and the broker with `SIGKILL` and find no
instance left.

Every instance has:

- **Worktrees:** each ready worktree read-write at its own path, each its
  own mount.
- **Git metadata:** the mount chain below.
- **Shared directories:** the configured host directories (`shared`,
  none by default), read-only by default at their real paths, so the
  human can hand the agent files; the agent hands files back in the
  workspace tree, which the human reads. A directory configured
  read-write joins every workspace that shares it, so it is a channel
  between workspaces and is the human's explicit choice. A template may
  name its own shared directories in place of the configured list
  (§7, §15), which is the human's choice as the list is.
- **System:** the system's executable and library trees and a selective
  `/etc`, read-only, and td-agent's own tool host and td-txt, read-only;
  on td, a template may put a Flathub runtime at `/usr` (Runtime,
  below). No cgroupfs, no `/sys`.
- **Home and runtime:** the conversation's private executable `HOME` and
  persistent `/tmp`, `/var/tmp`, `/dev/shm` and `/run`, backed by private
  directories in its ledger account on td, or under its jail directory
  on a development host. Jobs mount the same backing paths;
  their exit reaps processes without deleting caches, sockets or logs.
  `/dev/shm` stays noexec. These are disk-backed, with no tmpfs size cap.
  Removing the conversation removes this state; reopening retains it. The caller's home is absent except through the
  worktrees and shared directories, so `~/.ssh`, keyrings and the agent's
  own state are invisible, not merely unwritable.
- **Network:** ordinary development shares host networking (§10). Review and
  maintenance instances retain isolated loopback. Development permits Unix
  sockets; reaching host services is an intentional part of its authority.
- **Limits:** none yet; the instance is placed
  under its conversation, on a host as a descendant of its conversation
  process, where later limits attach (below).
- **Isolation:** private PID, UTS, and, where the kernel provides it, IPC
  namespaces (td today does not, `applications/kernel-prerequisite.md`);
  no new privileges. The development syscall policy allows ordinary
  x86-64/i386 code, threads, clone3, nested isolation and mounts,
  debugging and io_uring under kernel permissions. Keyrings,
  handle-based filesystem access, BPF and a small host-administration
  roster remain denied (`applications/jail.md`). Reviews and Git
  maintenance keep their separate restrictive filter.
- **Inheritance:** no descriptor but the instance's pipe, no runtime
  directory, and an environment scrubbed to `PATH`, `HOME`, `TMPDIR`,
  `LANG` and `TERM=dumb`, plus `SSL_CERT_FILE` and `SSL_CERT_DIR` when
  the jail finds the system CA bundle. `PATH` begins with the host's own `PATH`
  directories as they resolve, those inside a system tree the instance
  binds, each once and at most 16 (`jail::system_path`, td-jail's
  `path` spec key); the admitted read-only programs follow, then td-jail's
  fixed list. A store-based
  host's tools, in a profile under the home that no instance binds but
  resolving into its store, are so found by name: the model's `git
  commit` and `cargo build`. They are resolved at each launch, so a
  profile changed or collected since is followed.

**The git mount chain.** Commits happen inside the jail, so a workspace
repository's objects, refs, index and logs are writable there, and
everything there is jail-controlled. Two rules keep that from reaching
outside:

1. No git outside a jail ever opens the workspace repository (§9). Git
   follows symbolic links the jail plants in `logs/`, `refs/`,
   `FETCH_HEAD` and the message files, and would append to or truncate
   whatever host file they name, so every git operation on it runs in a
   jail instance, where such a link reaches only what the instance can.
2. The files that tell git what to execute or where to look are
   read-only, so the git worker's maintenance git and the human's
   read-only git in a worktree act only on td-agent's configuration. A
   model's own git in a `shell` call also reads the workspace HOME's
   `~/.gitconfig`, which the model can write; that reaches only the jail.

Bind mounts protect a path only while no directory above it can be
renamed: the kernel refuses to rename a mount point but moves a mount with
a renamed ancestor. So every directory on the path from a mount top to a
protected entry is itself a mount. The isolated filter refuses mount APIs.
Development permits nested isolation after dropping capabilities in the
owning namespace; the kernel locks inherited mounts and their readonly flags
against the child's namespace. Nonrecursive clones cannot split locked Git
submounts from their parents (`applications/jail.md`, live development
oracle). The chain:

- the workspace repository `<repo>.git`, read-write, as a mount, with
  `config`, `config.worktree`, `commondir`, `shallow`, `hooks/`, `info/`,
  `remotes/`, `branches/` and `worktrees/` bound read-only on top of it;
- its `objects/`, read-write, as a mount, with `objects/info/` (which holds
  `alternates`) read-only on top of it, and the store's `objects/`
  read-only at its own path, for the alternates to reach;
- each `worktrees/<id>/`, read-write, as a mount on the read-only
  `worktrees/`, with its `commondir`, `gitdir` and `config.worktree` bound
  read-only on top of it;
- each worktree, read-write, as a mount, with its `.git` file bound
  read-only on top of it.

td-agent creates every protected entry itself, outside any jail, before
any instance binds it: the repository's files, `commondir` naming the
repository itself (`.`), since git refuses an empty one, and the others
empty where git expects none, and for each new worktree its directory,
its `.git` file and its `worktrees/<id>/` with `gitdir`, `commondir`
and an empty `config.worktree` (the protected entries) and `HEAD`
(written once, writable afterwards), each with a fresh `mkdir` or an
exclusive, no-follow create, so nothing the jail planted is reused. A
protected file is its owner's to write (td-jail refuses one that is
not, so that its read-only probe fails for the mount alone). These are
plain files td-agent writes, not git run on the repository. `worktrees/` is
read-only in every instance, maintenance included, so no jailed process
creates, moves or prunes a linked worktree; a maintenance instance then
only checks the new worktree out.

The repository's `config` is td-agent's, read-only, and sets what a jailed
git needs and nothing it could misuse: the human's `user.name` and
`user.email`, `core.sparseCheckout` and `core.sparseCheckoutCone`,
`branch.autoSetupMerge=false` (so `git switch -c` does not try to write
it), `submodule.recurse=false`, `core.fsmonitor=false`, `core.hooksPath`
naming an empty read-only directory, `gc.auto=0`, `maintenance.auto=false`,
`diff.ignoreSubmodules=all` and `status.submoduleSummary=false` (so the
human's read-only `git status` in a worktree never starts a git in a
jail-made submodule, which would read that one's configuration),
`rerere.enabled=false` (rerere otherwise switches itself on when a
jail-made `rr-cache/` exists), and, for the git worker's own gc,
`gc.writeCommitGraph=false`, `repack.updateServerInfo=false` and
`gc.worktreePruneExpire=never`, since `objects/info/` and `info/` are
read-only.
There is no `extensions.worktreeConfig`, so no `config.worktree` is ever
read. What therefore fails in the jail, by design: `git config`, `git
remote`, a `git sparse-checkout` that names or changes the sparse mode, adding
worktrees and submodules, and gc; the git worker does gc in a
maintenance instance.

**System view.** The jail's private PID namespace and missing `/sys`
mean no command in it can see the machine's other processes, so a
question such as what is using the CPU has no answer inside it. Handing
the jail the host's `/proc` would answer it and undo the jail: without
Landlock, a same-user process's `/proc/<pid>/root` is a read-write way
into the whole home. A template that turns the system view on
(`system = true`, §15; the dialog's System view, §7) instead gives its
conversations `system_status` (§12), which the conversation process
runs outside the jail and which reads procfs and sysfs alone (the
user database for names): uptime, load, CPU use over a one-second
sample, memory and swap, pressure stalls, thermal zones' and hwmon
chips' temperatures, batteries, and the processes busiest by CPU or
resident memory, with pid, state, threads, user and command line, at
most 100, optionally only those whose name or command line holds a
given text. CPU use is each process's ticks between two samples a
second apart, timed from the middle of each; a process is matched
across them by pid and start time, one started after the first counted
from nothing, and one the first missed, or a pid used again for an
older process, shown `?`. It starts no program, writes nothing, never
opens a process's `environ`, `mem`, descriptors or `root`, and the jail
is unchanged; a command line is the kernel's copy of the process's
argument memory, which for a process that rewrote its title may run
into its environment. It runs on a thread of its own and is answered
after at most 10 s: reading a command line takes that process's memory
lock, which a process stuck on a hung mount holds, so past that the
call says so and the thread is left to finish; until it has, a call
says so at once rather than start another. Turning it on is the
person's standing decision, so a call asks no card in either mode. What
it does disclose is every process's command line, other users' included
where procfs shows them, which can hold a secret passed as an argument;
that goes to the model's provider as any tool result does, and the
setting's label and §15 say so. A row shows 200 characters of it, but
the filter reads 4 KiB, so that is a width, not a bound on what is
disclosed. The flag is read from the template as the settings give it
now, as its network policy is, so turning it on, or the settings
changing otherwise, takes effect at the next turn; turning it off, or
removing or renaming the template, takes it away at once, even while a
turn runs: from the next call and the next request's tools. The
built-ins never have it, and a review has none.

**What the jail does not protect.** Anything outside the jail that later
acts on a worktree or shared directory is a persistence channel, and much
of it acts with no decision by the human:

- language servers that build or expand on open or save (rust-analyzer
  runs `build.rs` and proc macros);
- direnv and `.envrc`;
- file watchers and sync clients;
- the human's own git in a worktree: read-only commands act on
  td-agent's configuration, but a writing command (commit, checkout,
  fetch) appends to reflogs and writes message files through whatever
  links the jail planted there. The human reviews through td-agent's
  diff view or the publish repository, not by committing in a worktree;
- git repositories other than td-agent's own: a nested `.git` the jail
  creates inside a worktree, which the human's git or prompt may read,
  and the human's own repositories in a directory a workspace may write,
  whose hooks and configuration the jail can change and the human's git
  then obeys;
- the human's global git configuration acting on jail-written content: a
  `.gitattributes` naming a filter the human configured, such as LFS;
- and the ordinary case: a build script, Makefile, `.cargo/config.toml`
  or test the human runs.

A coding agent writes code for the human's machine to run, so this is
inherent to the product. td-agent shows the diff of each step's file
changes, and its workspace card recommends against opening an untrusted
workspace in tools that execute on open. The design claims no more than
this.

The human's own repositories are named before they are given
(`repositories_warning`): on `request_directory`'s card for writing, and
in a note for a directory workspace and for a shared directory, a
template's included, that workspaces may write. The look is at the
directory itself and three levels below, at most 4,096 entries, through
no link and into no repository found; past the entries it says there may
be more, and never refuses for that. The warning points to a repository
template, whose workspace commits without reaching the human's `.git`.
Read-only `.git` mounts are not used: they would stop commits, and a
nested repository can be renamed away and another made in its place. What
is refused is a directory inside a git directory, which nobody's work
needs written: as a directory workspace always, and as a shared directory
or a grant when it is to be written.

**Admission.** Every worktree, shared directory, the workspace root, any
extra directory granted later, and every mount of the git chain passes the
source checks of td-jail's filesystem grants (`applications/jail.md`):
canonicalization with links refused, type, device and inode checked before
and after the bind, comparison by mount identity, and refusal of overlap
with td's reserved trees and state. The `workspace` kind departs from
`applications/jail.md` in three ways its amendment names:

- its targets are the sources' real paths, where a
  `applications/jail.md` home grant is mounted at `/home/td/<rel>`;
- it nests the read-only and read-write mounts of the git chain, where
  `applications/jail.md` refuses overlapping grants; no other overlap is
  admitted;
- worktrees are not mounted `noexec`, because `shell` runs code built
  there (`cargo test`, `./run.sh`); they stay `nosuid,nodev`.

td-agent then refuses, for every one of those sources, on top of
`applications/jail.md`:

- one that is, contains, or lies inside td-agent's configuration
  directory, its state directory, its jail directory, the publish
  repositories, or the caller's runtime directory (`/run/user/UID` when
  `XDG_RUNTIME_DIR` is unset), other than the parts of the data
  directory the git chain binds and a conversation's own instance home
  and scratch workspace, which td-agent makes in its jail directory;
- one that is, contains, or lies inside a credential location: `~/.ssh`,
  `~/.gnupg`, `~/.aws`, `~/.azure`, `~/.config/gcloud`, `~/.config/gh`,
  `~/.netrc`, `~/.git-credentials`, `~/.config/git/credentials`,
  `~/.cargo/credentials` and `~/.cargo/credentials.toml`, `~/.npmrc`,
  `~/.pypirc`, `~/.docker`, `~/.kube`, `~/.password-store`,
  `~/.local/share/keyrings`, td's own credential and secret stores, or a
  browser profile; a configuration home's (`~/.config` and
  `$XDG_CONFIG_HOME`) `autostart`, `systemd`, `environment.d` and `git`,
  which the session or git runs from; a data home's `applications`;
  and sandboxed applications' `~/.var/app` and `~/snap`. These lists
  are the workload grant table's (`engine/src/workload_grants.rs`,
  td-authd/DESIGN.md, "Workload grant table"), one copy: no grant of
  the human's files names one either;
- a shared or extra directory that contains a worktree or any part of the
  git chain, which would make a protected entry's ancestors renamable;
- a shared or extra directory, or a directory workspace, that is,
  contains, or lies inside `workspace_root`, so that no workspace reaches
  another's tree; and td-agent creates no worktree under a path a live
  grant covers;
- any of the above reached through a bind mount: td-agent compares the
  grant, and every mount at or below it, with each refused place by
  device and the path within it, as `/proc/self/mountinfo` gives them,
  and a place not made yet by where it will be, its deepest existing
  ancestor resolved;
- a directory workspace, or a shared or extra directory the model may
  write, that is or contains a program td-agent runs or binds (td-jail,
  td-txt, td-agent itself, each by the path it resolves to, which is
  the path it is run by), or that is or contains a directory on
  `PATH`, `~/bin`, `~/.local/bin` or `~/.cargo/bin` (one inside them
  puts nothing there): the model could replace its own jail, or the
  `cargo` that builds it. td-jail refuses the same by mount identity
  for its own executable and the spec's programs. The programs run are
  the ones `./install-apps` placed in `~/.local/lib/td`, which no
  workspace may write; the checkout they were built from is never
  needed by them and is granted, or not, like any other directory.

**Limits.** None are set yet, and the status row says so.
td-jail's application launch sets the package's `RLIMIT_DATA` on every
instance even with `cgroup-root=none`; the `workspace` kind sets no data
limit of its own, and keeps, never raises, any limit it inherits, as
td-builder's `run-capped` keeps a tighter ambient one. The limits are
designed so that adding them later changes no structure. On a host every
process a conversation causes, its jail instances and everything in
them, descends from its conversation process (§2), and td-jail's host
launch, configured with `cgroup-root=none` as
`applications/host-mode.md#what-it-is` requires today, leaves each
instance in its launcher's cgroup. The later design is then additive:

- **A node per conversation.** On a host with a delegated cgroup v2
  subtree, the broker moves itself into a leaf of its own,
  never the delegated root, and creates one node per conversation; each
  conversation process joins its node by writing to the node's
  `cgroup.procs` before starting anything. Every instance inherits the
  node, whose `memory.max`, `memory.high`, `cpu.max` and `pids.max` then
  bound the whole conversation, with `memory.swap.max` equal to
  `memory.max` as td-jail writes it (`applications/resource-caps.md`), since the
  desktop's zram pool is charged to no cgroup. Joining a cgroup is a
  file write, so td-agent still needs no `unsafe`. A node per workspace above its
  conversations, and a total above those, hold no processes and are the
  same mechanism one level up.
- **A leaf per instance.** cgroup v2 lets a node either hold processes
  or enable controllers for children, not both. So splitting a
  conversation's node into a leaf per instance, with `memory.oom.group`
  set so an out-of-memory kill takes one instance rather than the
  conversation, puts the conversation process in `<conversation>/self`
  and each instance in a sibling leaf. That needs td-jail to place an
  instance under a caller-named node; today it creates exactly
  `<owner>/<instance>` and refuses deeper membership, so that is a
  td-jail amendment of its own.
- **Without a delegated cgroup**, a per-process `RLIMIT_DATA`, which
  td-builder's `run-capped` uses for test binaries, is inherited across
  fork and exec. It bounds each process, not their sum, so it caps a
  runaway allocation but not a conversation's total; it has no CPU
  counterpart that throttles (`RLIMIT_CPU` kills). Setting it needs
  `unsafe` that td-agent does not carry, so it would be td-jail's to
  apply to an instance's entry.
- **On td**, root launches confined instances under the conversation's
  slot account, in that account's workload delegation. They are root's
  descendants, and the client's channel binds their lifetime to the
  conversation. A future aggregate limit must cover that delegation as
  well as the conversation process; ancestry alone cannot impose it.

The placement rule keeps one conversation process per conversation.
Development-host instances and unconfined tools remain descendants of
their conversation process; no host instance may
move out of its launcher's cgroup. Confined td instances belong only to
that conversation's slot delegation and end when their client closes.
The broker runs no conversation tools. Its git worker's imports and
pushes would take a limit of their own (§9); a `/review`'s staging import
remains the conversation process's child (§15); the review controller
also remains there, while its confined td tools run under a leased review
account's delegation through root.

**Mechanism.** td has one confinement implementation, td-jail
(`applications/jail.md`), and td-agent does not grow a second one. The jail is
a new td-jail launch kind, `workspace`, whose policy is the list above.
It grants no Wayland, bus, audio, fetch or tty, binds the admitted sources
and the git chain, and runs the tool host as its entry. That kind is
specified by td-jail, APPLICATIONS.md and UNSAFE.md.

**On a development host.** td-jail's `--host` launch
(`applications/host-mode.md#what-it-is`) already runs for an
unprivileged caller inside a user namespace it creates; the capability
its stage 1 raises is the new namespace's. The `workspace` kind differs
from `applications/host-mode.md#what-it-is`'s host application launch in
ways its `applications/host-mode.md` amendment must name:

- `applications/host-mode.md#what-it-is` launches a materialized
  package, and its applications need the caller's Wayland socket and a
  local td-busd socket. A `workspace` instance runs the installed tool
  host and td-txt, which the same `./install-apps` that installs
  td-agent builds from the checkout, bound read-only into the instance,
  with no package, no Wayland and no bus. A td-agent broker running when
  `./install-apps` replaces it starts later conversations from the new
  file, which work. The conversations it already runs, and its own
  archive and delete survey, find their file gone: their workspace
  preparation and tracking are refused, and so are their tools unless
  they had already found their programs, which then run the newly
  installed td-jail and tool host;
- `applications/host-mode.md` refuses to borrow the host's own `/etc` or
  system trees, but a coding agent's tools on a host are the host's: its
  compiler, git and shell. The `workspace` kind binds them read-only,
  for that kind alone, as an availability divergence;
- `./install-apps` builds td-jail and td-txt from the checkout and
  installs them beside td-agent, td-net's launch names them to it, and
  td-agent writes each instance's spec for td-jail under
  `$XDG_STATE_HOME/td-agent/jail/` (below).

If that amendment is not made, tool execution is refused by name on a
host. There is no silent unconfined fallback.

**The td-jail kind.** The `workspace` kind is
`applications/jail.md`'s `td-jail --workspace LAUNCHER-PID SPEC [ARG...]`,
with `applications/host-mode.md#the-workspace-kind-on-a-host`
naming its host divergences, and it settles four things this section
left open. On a development host,
the spec is td-agent's to write, per instance: an ordered keyfile of the entry and td-txt, the home, the
worktrees and the shared directories, read-only or read-write, kept
outside every directory it grants, since the instance runs as the
caller and could otherwise rewrite the next instance's spec. The
lifetime pipe is the channel itself: td-jail requires the instance's
standard input and output to be one stream socket, the tool host's
framed protocol runs over it, and the tool host ends when it closes;
on a development host, for an entry that is not reading, the outer process's parent-death
signal, checked against its parent as stage 1's is, ends the instance
with its launcher, so td-agent starts td-jail from the conversation
process's main thread. `/tmp` and `/var/tmp` are fresh, private and
executable, since worktrees are executable anyway and test suites run
scripts they write to `TMPDIR`; development's private home is executable. The kind refuses
every overlap between its directories; the git chain's nesting is not
an overlap of directories but mounts td-jail derives from a repository's
fixed names ("The chain", below). td-agent's own
refusals above (its state, credential locations, `workspace_root`) are
td-agent's, applied before it writes a spec; td-jail's are the reserved
trees, the caller's real home, overlap and links. The
kind's own live test launches it on a socket, reads its plan back from
inside, and is ignored where unprivileged user namespaces are absent.

**The chain.** td-jail binds the chain above
from two spec keys (`applications/jail.md`, The `workspace` kind): a
`checkout`, a worktree whose `.git` file is bound read-only over it,
and a `repository`, a workspace repository read-write with every
protected entry of the list above bound over it from fixed names, the
read-only `worktrees/` enumerated for each linked worktree's directory
and files. Nothing of the chain is named by path in the spec, so a
launcher cannot misplace a link, and an entry that is missing, a link,
or a file with a second name refuses the launch, since an absent entry
cannot be protected and td-agent creates every one first. Beside a
repository, a plain `worktree` holding a `.git` is refused, since its
`.git` could be pointed at a repository the jail made; a git worktree
is a `checkout`. The plan's paths take at most 384 KiB of stage 2's
argv, counting each word's overhead, which assumes a stack limit of at
least 2 MiB. Stage 2 derives each repository's required links itself,
from the fixed names and its read-only `worktrees/`, with their modes
(only `objects/` and each linked worktree's directory writable), and
requires the plan's to be exactly those; a link inside a worktree may
only be its `.git`. A protected file must be its owner's to write. It
reads each link back as the one mount at its path, mounted on the link
or top it lies in, so that it is the mount seen there; of its kind and
mode, a writable one written and a read-only one refusing a write with
`EROFS`; and refuses any other mount below a repository. The store's
`objects/` reaches an instance as a `read` directory at its own path.
td-jail checks an entry's kind and names, not its content, so td-agent
makes every `.git`, `gitdir` and `commondir` afresh, never one that
was ever jail-writable ("The layout", below). The
kind's live test lays out a linked worktree as td-agent will and, from
inside, finds every protected file unwritable, unremovable and
immovable, every protected directory unwritable and immovable, the
writable links writable, the store read-only, and a jailed git
committing through the linked worktree and reading the repository
through its root. Mounting no chain, a writable one, or one lacking
`config` fails its readback; one out of order fails at its own mount,
and the stacking check is proved apart, on mountinfo with a hidden and
a doubled link.

**The layout.** `src/repo.rs` lays a
workspace repository out as the chain above protects it, as plain
files td-agent writes outside any jail: `create` makes the repository
over a store, `add_worktree` a linked worktree. Each
is built complete in a staging directory beside the repository, each
file an exclusive create written through to the disk, and renamed into
place whole: the repository at its path, a worktree's id directory
into `worktrees/`, which no jail can write, so no instance finds one
half made and a crash leaves its debris beside the repository rather
than as an id td-jail would refuse to launch over. A repository, a
checkout or an id that exists, or a link planted at one, is refused and
never written through; a refused call removes only what it made; the
paths written into git's files are the ones they resolve to, as
td-jail binds them; and a repository holds at most 32 worktrees, as
many as td-jail binds. td-jail reads `worktrees/` at both of its
stages, so a worktree added while an instance over its repository is
starting fails that launch: the caller adds them while none is. The
repository holds `HEAD`, the configuration above (the identity from
the git worker's copied global file, quoted; `core.hooksPath` its own
empty, read-only `hooks/`; no `extensions.worktreeConfig`),
`commondir` naming itself, an empty `config.worktree` and `shallow`,
`objects/info/alternates` naming the store's `objects/`, and its
directories. A worktree's id is letters, digits, `.`, `_` and `-`; its
`worktrees/<id>/` holds `gitdir` naming the checkout's `.git`,
`commondir` naming the repository, an empty `config.worktree`, `HEAD`
naming its branch, and `info/sparse-checkout` with the entry's paths
as cone patterns, as `git sparse-checkout set --cone` writes them (no
`sparse` is the whole tree, an empty list the top's files alone; a
path segment git would read as a glob or a comment is refused); the
checkout holds only its `.git`. A maintenance instance is td-jail's
`workspace` kind with td-agent as its entry, run as `td-agent maintain
TASK...` by `jail::maintain`, which blocks its thread, kills the
instance past its time, and reads the entry's one line of answer, `ok`
or `failed` and a reason, from the channel; its policy binds the
checkout, the repository with its chain and the store's `objects/`,
which `jail::Policy` now names (`checkouts`, `repositories` and
`objects`, the last no root of the tool host's). Its git is the
host's, by the path it resolves to, which the kind's system trees
bind, run with a cleared environment, `GIT_DIR` the linked worktree's
directory and `GIT_WORK_TREE` its checkout, no system or global
configuration, `HOME` naming no directory, and hooks, fsmonitor,
attributes and excludes files, submodules, every protocol and auto gc
off on its command line. Its first task, `checkout`, trusts
nothing in the id directory, which is the jail's to write once it is
in place: it refuses one holding an `index`, makes the branch at the
base with `update-ref` and an empty old value, sets `HEAD` to it, and
reads the branch's tree by its id with `read-tree --reset -u`, which
the sparse patterns select and which overwrites what a broken run left;
a checkout that fails after making the branch removes it while it is
still where it was made, so the task can be asked again. It is run only
before its repository is recorded prepared (§7,
"Preparation"), when nothing but these tasks writes the repository,
which it cannot itself check: so it clears the locks a killed git left
(the worktree's `index.lock` and `HEAD.lock`, the branch's and
`packed-refs.lock`) and keeps a branch already there, which only an
earlier run of it, cut short, made, checking that out instead of the
base; that one worktree's branch is no other's is the workspace
record's to hold, which refuses a branch named twice for one remote.
Its second, `survey`, writes nothing: `git --no-optional-locks status
--porcelain=v1 -z --untracked-files=all` counts the changed and
untracked files, ignored ones aside (past its 64 KiB answer, "more
than could be counted"), writing no index, and an index lock a killed
tool left stops nothing; `rev-list --count --exclude=refs/remotes/*
--exclude=refs/td-agent/* --all --not BASE...` the commits any ref
but a remote-tracking one (upstream's, which `track` sets) or one
under `refs/td-agent/` (an older td-agent's step snapshots, §12)
reaches that none of the bases do, which td-agent passes from its own
record, every base of the repository's worktrees;
it answers `changes N ahead M`, read back as the jail's word, nothing
more. A workspace
repository is never fetched into: its third, `track`, sets each base's
remote-tracking ref with `update-ref --no-deref` to the commit the git
worker resolved in the trusted store, whose objects the alternates
already reach, so its empty
`shallow` (which makes git call it shallow) matters to no command
td-agent runs; commit, log, counts and export do not depend on it. The
live test in `tests/jail.rs` checks a sparse worktree out in a
maintenance instance, refuses a second run, and in a shell instance
commits as the identity the configuration names, cannot write
`config`, widens the cone with `add` and narrows it with a plain `set`,
and cannot name the sparse mode, which leaves the patterns as they
were.

**Root intake client.** `src/intake.rs` implements the workspace verbs of
root's intake (td-authd/DESIGN.md, "Workspace instances"). Slot names
use the ledger's fixed `agent-N` and `review-N` pools. Creation distinguishes
`exists` from other refusals; status distinguishes absent, free and held,
and accepts only canonical uids in the workload range. A launch encodes
entry arguments as hex words and sends the policy's directories by role,
relative to the human's canonical home. It refuses directories outside
that home, roles the shared grant validator rejects, overlapping plans,
more than 32 entries, invalid runtime/profile combinations, more than
128 arguments, NUL arguments and requests exceeding 64 KiB. The account's
home and scratch paths are root's to choose, never sent by the client.
On td, confined conversations use it for every tool-host instance,
background command, MCP server and repository maintenance operation.
Reviews use it for checkout maintenance and tools under their leased
`review-N` account, with the isolated profile (§2).
The product configuration's presence selects this path; an inspection error
refuses. Its absence alone selects the documented development-host launch,
never a refusal from root. Connecting waits up to ten seconds for a missing
or not-yet-listening intake socket, including at boot.

`workspace_slot.rs` reserves one `agent-N` per conversation, shared by all
instances. Reservations are private files under the canonical human home's
`.local/state/td-agent/workspace-slots`, named by slot, containing the
canonical state directory's `conversations/ID` path. One private lock,
released with `LOCK_UN` before its close, orders all state directories'
reservations and deletions. Reads refuse linked, shared, nonregular, oversized or malformed records. An allocation first
finds its existing reservation; otherwise it skips reserved slots and root's
held slots, durably records ownership before creation, and keeps that record
on failure so a retry resumes it. A restarted conversation reuses its own
held account. Unclaimed held accounts are never inherited or emptied.

A claim is kept while a free slot remains, whatever became of its
directory. When all 960 are claimed, an allocation takes one back: that
of a conversation certainly deleted (its state directory is there, and
neither the conversation nor its tombstone is) first, then that of the
conversation unused longest, by its log's and its claim's times, and none
used in the last seven days, which is looked at again once the
conversation's own lock is held. So one that is open or was used
meanwhile is passed over, and root refuses one whose programs still
run, which is passed over too. In order: root says what the slot holds, a
mark in the conversation's directory if it holds anything, root's
deletion of the account, the receipt, the claim. Only a refusal in which
root itself says that no file went (td-authd/DESIGN.md, "Creation,
deletion and grants") takes the mark away again. After every other end of
the deletion it stays: a refusal without that word, a broken or missing
answer, a wait that ran out. A mark too many says of files still there
that they may be gone; a missing one would hide a loss. Such an end also
ends the attempt, with its reason, so that one attempt costs at most one
conversation its files; the next attempt begins with conversations that
have no mark. Where this attempt wrote a mark, the error also advises to
try again; where it wrote none, the next would meet the same workspace,
and the error gives the reason alone. A mark that already stood stays.
The conversation itself, its log and the human's granted directories stay.
When it is next opened, the mark becomes a notification the person and
the model both see: the workspace's own files may be gone, and a new
one is made. A log too full to take a message opens without it. With no
slot to take back, the refusal says that all 960
are in use and that deleting conversations frees them, or, when root
refused one, which and why.

The pool uses its operation's allocation policy for names, lock paths,
owner paths and receipts. A scan reuses one pathname for all 960 claims.
Acquisition prepares the returned slot name before writing a fresh claim.
Release prepares the receipt path before asking root to delete the account.
Review-slot selection uses its operation's policy for the staging paths.

Conversation and review operations supply the allocation policy for their
slot intake requests. A name-only request fits in fixed storage. The
transport reserves the bounded reply before dispatch. Each pool scan or
reset reuses one reply buffer across its requests, including the held-slot
response to creation. Known refusal words survive diagnostic exhaustion.

Before any tools start, initialization checks the slot reservation under
the pool lock. If the owner already has a matching `ready-agent-N`
receipt, its home and scratch are ready for reuse. Otherwise root empties
and recreates the claimed account before td-agent writes the owner's
receipt. An interrupted initialization can retry before any tool receives
the account.

Deletion renames the conversation to its tombstone first, asks root to end
and empty its slot, then removes the reservation. A refusal retains the
reservation and tombstone; startup retries before removing the tombstone.
Deleting the account's contents is idempotent across a crash. The human's
granted directories remain the human's; normal conversation deletion owns
its scratch worktree and repository trees as before.

Root chooses the entry, td-txt, home, scratch and spec. No client-owned
spec or private runtime is created for a product conversation. Its client
shuts the channel's write half on drop and waits at most five seconds for
it to close; root monitors that half-close independently of the entry's
reader, kills and reaps its helper, and attempts to release the instance's
views. Root returns its active claim before the channel reaches EOF.
Maintenance accepts its bounded structured answer through EOF; an absent
or malformed answer fails, with root's launch log named. Its entry's exit
status is logged by root, not appended to the tool protocol.

`workspace-probe` also supplies the sandbox oracle's bounded network-table
checks (td-sandbox/DESIGN.md, "Validation"), with no added authority.

The image's `agent-workspace-evidence` unit runs `workspace-oracle` as the
human, only under `td.autotest=1`. With no model or API key it creates two
real directory conversations and drives `Bench`'s MCP/program path. It
checks distinct workload uids, idmapped writes owned by the human outside,
ungranted directory and world-readable-file refusal, persistence of the
reservation and private files across reopening,
a nonreading entry ended on client disconnect, and reuse of an emptied
home and all four scratch directories. It deletes its conversations and
also stages both a CLI source repository and the GUI's bare `/review`
repository under conversation state, exercises concurrent review accounts,
read-only source and metadata, private scratch and home, trace exclusions,
empty slot reuse, and refusal of a direct human td-jail launch. It prints
the shared workspace marker only after success; the system td-vmm
oracle requires that marker on each desktop oracle boot.

The socket transport is shared with td-sandbox in
`engine/src/workspace_intake.rs`: bounded dialing, a two-second write
wait, at most two minutes for a launch answer and ten for other requests,
and bounded answer storage. A launch consumes exactly its `ok` line and
returns the connection with no timeouts, preserving the tool host's first
byte. This answer only accepts the launch; failure after it is reported
in `/var/log/svc/workspace-intake.log`. No failure starts a local jail or
an unconfined tool host.

**The development-host launch.** `./install-apps` installs
td-jail and td-txt from the checkout beside td-agent, and td-net's
launch names them in `TD_AGENT_JAIL` and `TD_AGENT_TXT`; without them
every tool is refused with that reason. `jail::launch` writes an
instance's spec, mode 0600, under a 0700 directory of the caller's,
creates the instance's 0700 home, and starts `td-jail --workspace PID
SPEC tool-host --txt /opt/workspace/bin/td-txt --root DIR...` with one
end of a stream
socketpair as its standard input and output and an empty environment;
the tool host's roots are the worktrees and the shared directories,
never the home. td-jail must be named `td-jail`, since its argv[0]
selects its kind. td-jail's own standard error is read into a bounded
tail of bytes, decoded whole, that any failure of the host's channel
reports with how td-jail ended. Dropping the client kills td-jail's
outer process, which takes stage 1 and the whole instance with it
through their parent-death signals, removes the spec, and waits, at
most five seconds, for the instance to let go of the channel. The
instance's stage 2 holds it, so the wait ends as the namespace's init
exits; the kernel kills that namespace's last processes as it does,
and a system call already under way in one of them may still complete.
The drop blocks its thread for that wait, and the first channel failure
for up to two seconds while td-jail finishes its account.
The caller names the spec directory; a conversation's are under
`$XDG_STATE_HOME/td-agent/jail/`, outside `/tmp`, which td-jail
reserves, and a specs directory and a home are named as they resolve.
Ignored live tests, which name
td-jail and td-txt as the launch does, run file, grep and shell calls in
an instance and read its confinement back from inside, and kill a
launching process with `SIGKILL` and find no process of its instance
left, the command it was running included.

**Unconfined workspaces.** The one way to run tools without a jail is a
choice the human makes through Diagnose or Directory…, unconfined.
Diagnose creates an unconfined Empty workspace for system troubleshooting;
a configured template's and a repository workspace are always jailed.
It is shown in the status row and the list. Its commands have the whole
of the conversation process's environment and nothing stands between
them and the machine; what td itself does not ship they lack as the
person does. They can reach the key file, the store and the publish
repositories, the fetch and egress sockets, the
human's SSH agent, and the control socket, through which they could
answer their own cards; it is a decision to trust the model with
everything the human has, and its card says so.

The chooser lists `Diagnose, unconfined` and `Directory…,
unconfined` after the templates (§7, "Templates"); either
opens a card, the second once its folder is chosen, titled `Run without
the jail`, which says what the tools reach and that stopping a command
cannot guarantee that what it started stops, `Cancel` focused, and
only its action starts the conversation. Its meta records
`"unconfined": true`, fixed at creation, as its workspace is; the
window passes `--unconfined` beside `--workspace`, and the store
refuses it for any other kind, when it creates the conversation and
when it reads a meta. A meta written before reads as jailed.

Its tool hosts are td-agent's own `tool-host`, started by the
conversation process outside td-jail, one per call as a jailed
instance is (§12), with its roots and td-txt named by their real paths,
`--whole-environment` and the conversation process's own environment with
`TD_AGENT_TOOL` set, by which `td-agent tasks` knows a model's command, so
`HOME` is the human's own, and in a process group of its own. With `TD_AGENT_TXT` unset, `grep` and `sed`
are refused by name and the other tools run; one set but not an
absolute path to an executable refuses the workspace's tools, saying
why. A call ends as the tool host ends it: an interruption or a timeout
cancels it, and the host kills its `sh`. Dropping a host's client, as
a call's deadline, a killed background process or the conversation's
end does, shuts its channel, on which the host cancels every call it
runs and ends; only one still running a few seconds later is killed.
td-agent signals no process group here, so what
a command started beside its `sh`, in the background or under another
session, is not ended; nothing binds it to the conversation. A scratch
workspace is made under the jail directory as a jailed one's is, and
removed with the conversation. A
template's MCP servers are not started (§12, MCP servers), and
`request_directory` is refused, since every directory is reachable.

Approval is by containment. A read, `glob` or `grep` every path of
which, as it resolves when the call is judged, lies inside the
worktrees or the shared directories, and an edit or `sed` every path of
which lies inside the worktrees or the shared directories made
writable, and nowhere under a `.git`, is judged as in a jail (§11): the
reads run, the edit runs in `auto` mode and asks in `ask`. A directory
shared read-only, which a jail binds read-only, is so never changed
unasked, and nor is a repository's `.git`, whose hooks and
configuration the next git command runs. A path that does not
exist yet is judged by its nearest existing ancestor, and one with a
link that leads nowhere yet is not contained; neither is a path with a
`..` anywhere in it, a relative one, one written under `/proc` or
`/dev/fd`, which name the process resolving them, a patch that cannot
be parsed, or a `glob` pattern with a `..` segment. A link in the tree
to such a path is resolved as the conversation process sees it, which
differs from the tool host's view only in what names the process
itself. Every other call, `shell` and
its background form always, no allow rule releases: deny and ask rules
still apply, and a repeated call goes to the human (§11, Repetition). In
`ask` mode it goes to the human, the card naming that mode as why and how to
end it: being unconfined is the person's choice, not a reason to ask them. In
`auto` mode it is the
classifier's (§11), asked as a crossing is but with a policy of its
own, `prompt/classifier-unconfined.txt`: the state's action is of kind
`command` or `file`, its `detail` what `classifier::unconfined_call`
says the call does, the workspace named `, unconfined`, and the
command, or the file call's paths and what it writes, among
`untrusted`; Jev is asked `request` and `discloses` worded for a call
with everything the person has. Both allowing, it runs with no card,
its approval logged `by` `classifier`; otherwise it goes to the human,
the card saying why, then that the workspace is unconfined, and where
the call's own card says a jailed one runs, that it runs outside any
jail. A file call's state carries, as `action.resolved`, each path as
`contained` resolved it, quoted, so a link in the workspace that leads
out is judged where it leads; a part that does not exist yet is as the
model wrote it, and quoting keeps it to its own line. The `calls` of a
state name a `sed` call's paths as an edit's path is named, and are its
last 64. One with no command to judge, or
whose paths, written or resolved, are past the 8 KiB a state's field is
shown, goes to the human with nothing asked, as one whose payload is
past 32 KiB does. A card offers no "always allow" rule, though it offers
the person's "Allow all in this conversation" (§11), and one already
waiting is not released to the classifier by a change to `auto`. The
command's text goes to the classifier's models, as a crossing's
content does; no breaker counts its escalations (§11). The classifier sees
which files the agent wrote, not what it wrote: a contained edit runs
unasked in `auto` mode, so a test, build script or package script the
agent wrote runs as the person once a build or test command the
classifier allows runs it. The policy tells it to escalate a command
that would run such a file the person's task did not plainly need,
and a `.git` is never written unasked, but hooks a repository keeps
in its tree (`core.hooksPath`) are ordinary files, and nothing here
reads the code a command will run. The workspace's card says so.
`calibration/unconfined.json` is the shipped set of such calls, held
to the state's shape and to `unconfined_call`'s detail;
"Unconfined calls, the calibration", §11, records its runs. The check
is made outside the tool host, when the
call is judged and again just before it is sent, after any card, so a
link moved while the card waited refuses the call rather than being
followed out; a process the human allowed could still move one between
that last check and the call, which a jail would have bounded and
nothing here does.

`unconfined_without_jail` (§15) is the launch's fallback: where td-jail
cannot run (`TD_AGENT_JAIL` or `TD_AGENT_TXT` unset or unusable, td-txt
then given as above), the
window says so in a note and its chooser lists only the two unconfined
built-ins, a template's row being refused by name, rather than starting
conversations with no workspace. It is off by default, so a missing jail
never silently becomes an unconfined workspace: the human chose it in
configuration, and chooses each workspace on its card still.

**On td.** td-agent is a program of td's account outside application
confinement, as td-review and td-editor are, which the user chose
over a jailed application whose instances a new root
request listener would start. The launcher's card starts it through
td-authd's request `0c` (td-authd/DESIGN.md) from the account home, with
`TD_AGENT_JAIL=/bin/td-jail`, `TD_AGENT_TXT=/bin/td-txt` and
`XDG_RUNTIME_DIR=/run/user/1000`, where the fetch service's and the
egress relay's sockets are. It runs `td-jail --workspace` itself, which
td admits for its account alone (`applications/jail.md`), with td's `/td`
bound where its `/bin` links resolve; its tools' `PATH` is td's `/bin`,
then, in a workspace whose template names a runtime, that runtime's
`/usr/bin` (Runtime, below).
A broker of the image's `/bin/td-agent` lacking any of those three variables, as one
started over ssh does, starts over with it, so it has the same reach. One started over
ssh lives in sshd's cgroup leaf and ends when sshd stops; `td-jail --workspace` admits
the account wherever it is, its caps being unenforced either way, though a product
application that an unconfined workspace starts needs the session's cgroup.
td-agent so holds what the human holds; what keeps the model to a
workspace is the workspace jail and the approval policy (§11), as on a
host, not an application jail around td-agent itself. td-agent is a
standalone program: no boot test starts it.

**Named sandboxes.** A template's `sandbox` names an existing td-sandbox
profile. File → New template… and Edit template… expose it in the
Sandbox profile field; empty keeps the conversation's own workspace.
Saving checks the profile and asks root for its account and grants. A
missing or unreadable profile, absent account or unreachable intake
refuses the save or tool preparation, never falling back to another
workspace. The file also accepts `sandbox` on a template. The name uses
td-sandbox's ledger grammar and is kept in the saved templates file and
conversation setup. Changing it applies on the next preparation, without
restarting the broker. Profiles live on the broker's machine.

Such a template names no repository, shared-folder override or runtime
override: those conflicting settings refuse Save. Its tools work in the
sandbox account's existing home at the location selected by its profile,
and reach its existing grants, including
tools installed in that home. Top-level agent shares and conversation
directory grants are not added; `request_directory` directs the human to
td-sandbox's grant commands. Web fetch retains the template's separate
policy; commands and MCP servers use the sandbox's network policy.
A conversation previously made with repository worktrees refuses this
selection at preparation, so a new conversation must be made from it.

The broker and model API client stay outside the sandbox. Every tool host
is `/bin/td-agent sandbox-tool-host`, with `/bin/td-txt`, run through td-sandbox's
shared library and the existing root `run` intake in pipes mode. The
library shares the CLI's profile reader, intake codec and relay framing;
only stdout reaches the tool protocol, while bounded stderr is retained
for errors. No caller supplies a mount plan. Root alone chooses the
sandbox account, network and grant views for every launch. Each instance
has its own jail and channel; closing the channel ends that instance.
After launch, the tool connection carries a bounded root bootstrap: at
most 33 absolute UTF-8 paths (home and 32 grants), each at most 4096 bytes,
each preceded by its big-endian u32 length, with a zero length terminator.
The host reads this list under the caller's reservation allowance before
serving tool protocol frames on the same stream. These paths guide file
tools within the jail; they grant no mount. Keeping them out of the
hex-encoded root request allows all valid profiles to launch. The status
row says `network sandbox profile`; the model prompt reports the network
root returned, separately from web fetch.
Concurrent conversations and commands naming one sandbox intentionally
share its account and home, as commands in that sandbox do. They do not
register for `td-sandbox stop`, which selects a CLI session by its ID when several run.

Preparation rereads the profile and grants. A changed selection, runtime,
account, network or grant list retires the cached file host and restarts
MCP servers on their next reconciliation. Running calls keep their
existing jail until they end. Conversation/template deletion never deletes
the named sandbox or its files, and no per-conversation account is acquired
for these tool launches. A sandbox naming a Flathub runtime remains outside the
td control-plane build boundary (TRUST.md, "Trust zones").

The named-sandbox adapter retains specific allocation debt in the existing
String/Clone-based agent interfaces: `bench.rs` copies the selected name
and builds/clones the bounded Policy snapshot (home, at most 32 shares,
runtime); `broker.rs` and `config.rs` copy the name into template setup and
JSON fields; `conversation.rs` formats the grant-edit refusal; `ui.rs`
copies template metadata and formats the picker labels. These sites are
listed by category in `builder/allocation-debt/td-agent.tsv`. The new stdin
bootstrap and relay buffer growth use td-alloc; this is not whole-operation
allocation safety for the existing policy, config, JSON or UI APIs.

**Runtime.** A template of the configuration file may name a Flathub
runtime by its td name (`runtime`, §15), so its workspaces' tools can
run programs linked against a glibc userland td does not ship
(WORKLOADS.md, "Runtimes"). A template made in the window may instead name a sandbox whose runtime
it uses ("Named sandboxes", below).
The broker reads the configuration file's templates when it starts and
hands each one's runtime to conversations in their setup
(`broker::template_entry`; saving a template made in the window keeps a
configured one's as held), so a runtime set, changed or removed in the
file reaches workspaces at the broker's next start. A conversation
process takes it from its setup (`config::Client::runtime_for`) into
`jail::Policy`'s `runtime` by `Bench::prepare` at each turn; the
policy's cache and the MCP servers' launch hold it, so a setup naming
another would work the policy out again, replacing the file tools'
instance and restarting the servers (§12, Lifetime). Every development
instance of the workspace, its file tools', each `shell`, `grep`, `sed`
and background call's and each MCP server's, carries it in its spec as
`runtime=NAME`, after the profile and before the entry, where td-jail
reads it (`applications/jail.md`, The `workspace` kind); maintenance and
review instances never do, and keep the host's own trees. With a runtime
td-agent names no path directory and no alias source in `/usr`, `/lib`
or `/lib64`, which inside the jail would be the runtime's and which
td-jail refuses, so td's own `/bin` and `/td/store` directories remain
first.

td-jail is the authority, as for td-sandbox (td-sandbox/DESIGN.md,
"Runtime"): it refuses a name `FLATHUB_RUNTIMES` does not declare, any
runtime on a development host, where it would replace the host's `/usr`,
and one with no `current`, directing the human to install the runtime
in td-software (including `freedesktop-sdk-25-08`); otherwise it binds
that generation read-only at `/usr` with `/lib` and `/lib64` links into
it, supplies `/bin/sh` and `/bin/curl` from the runtime's Bash and curl
beside td's other `/bin` links, ends the entry's `PATH` with
`/bin:/usr/bin`, takes the
runtime's loader files into `/etc`, and holds the runtime's `current`
for the instance's life. Each refusal fails that instance's launch, and
the tool reports td-jail's reason. td-agent keeps the name to its
syntax alone (`flathub_app::valid_name`: 1 to 64 lowercase ASCII
letters, digits and `-`, shared with td-jail and td-sandbox through
`engine/src/flathub_app.rs`, as is the list of trees a runtime
replaces): a name this system does not declare loads, with a note
saying the template's tools are refused, so a runtime a later system
retires leaves the file readable and the other templates usable. A
declared one in a file read on a development host, which has no
`/etc/td-app.conf` (the test td-jail makes), loads with a
note too, since td-jail refuses it there. The window shows a lone note
of the configuration's itself, and several as a count. The name is
checked again when a spec is written, so it can never break a line.
If the templates' entries are too large to hand to conversations
(`SETUP_CLIENT_BYTES`), the broker hands none, and its note says their
workspaces bind no runtime; saving a template made in the window that
would make them so is refused, its error naming runtimes.

An unconfined workspace runs no runtime: only an Empty or Directory…
workspace can be unconfined, and neither has a template, so
`runtime_for` gives it none; `Bench::prepare` refuses to prepare an
unconfined workspace with one, and `jail::launch_unjailed` refuses a
policy that names one, since nothing would bind it.

The runtime runs as in any workspace jail (`applications/jail.md`, Runtime),
as the workspace's own ledger account on td, with the workspace's worktrees,
shared directories, network and the host-local sockets that reaches,
outside the application kind's bus, portal and Wayland boundaries, and
td's own glibc programs there can load its code. Its workspace is
therefore no place for td's control plane (TRUST.md, "Trust zones"):
anything td's `/bin` lacks resolves into the runtime's `/usr/bin`
(`gcc`, `ar`, `make`, `pkg-config`); td-builder's host provisioning on
td, whose `cc` is td-link, would take the first `gcc` on `PATH` as the
host C compiler when that one is not td-link, which there is the
runtime's; and td's glibc loads its gconv modules and locale data from
the runtime's `/usr`, and finds what a program loads or `dlopen`s by
name after its `RUNPATH` through the runtime's loader cache.
Building td's control-plane programs, `td-builder check`,
`affected-checks --run`, `ready` or `./install-apps` there would make
Flathub bytes zone-two tools. A template for td development names no
runtime. td-agent does not know which templates develop td, so
td-builder enforces it: td has no `/usr` (the system recipe pins it), so
on a system whose os-release says td and that has one, td-builder
refuses every verb but the few that build, compile, link or check
nothing (its sentinel, `engine-fingerprint`, `stop`, `check-host-stop`,
and `affected-checks` without `--run` or `--self-test`, which reads git,
the first `git` on `PATH`), and every argv0 applet, before it dispatches
(`main.rs`, `runtime_host_refusal`); its host toolchain provisioning
refuses again (`stage0.rs`, `HostFacts`). td-jail keeps td's os-release
in such a workspace, which a td-jail test pins. Cargo run outside
td-builder there is not refused: by hand, or by td-recipe-eval
building a missing td-builder (`check_runner.rs`,
`find_td_builder_self`); `cargo build` runs the runtime's tools before
any td-builder, and `cargo test` is refused only at its runner,
td-builder, once it has compiled.

## 9. Git

**The git worker** is the part of td-agent that runs git. It does so in
two places, and the line between them is the design. Outside a jail it
is the broker's, which holds the shared repositories, but for a
`/review`'s staging, which the conversation process does in its own
directory (§15); a
maintenance instance is started by the conversation process whose work
needs it, or for workspace maintenance no turn asks for by the
workspace's own conversation process (§2); the survey before a
deletion, whose conversation has no process left, by the window.

- **Outside any jail**, only on repositories no jail can write: cloning
  and fetching the store, importing into and pushing from the publish
  repository, computing a push's evidence there, and importing a
  `/review`'s pack into the repository it stages, which `td-agent
  review` then reads. The desktop source tools also read td-admin's
  root-owned repository (below). On a development host
  it runs the host's `git`; on td, the image's.
- **Inside a maintenance instance**, a `workspace` jail instance with no
  network that runs only the git worker's fixed commands, every git
  command that touches a workspace repository: checking out a worktree
  td-agent created (§8) and its sparse patterns, updating remote-tracking
  refs from the store (bound read-only), gc, the ahead-and-behind counts
  `conversations` shows, the cleanliness check before archiving or
  deleting, and exporting a commit for a push. Its git reads no
  configuration the model can write: `HOME` names no directory,
  `GIT_CONFIG_NOSYSTEM=1`, `GIT_CONFIG_GLOBAL=/dev/null`,
  hooks and fsmonitor are forced off on the command line as in the
  repository's configuration, and `GIT_DIR` and `GIT_WORK_TREE` are set,
  so a nested `.git` the model made cannot steer discovery. Everything
  it reports is still jail-controlled data, since the refs and objects
  it reads are the model's, and is shown as such.

Every outside invocation is fixed in shape:

- a cleared environment, to which only `PATH`, `LANG`, `HOME`,
  `XDG_RUNTIME_DIR`, `DBUS_SESSION_BUS_ADDRESS` and the human's SSH agent
  socket (which the copied credential helpers need) and the variables
  below are added, so no inherited `GIT_SSH_COMMAND`, `GIT_EXEC_PATH`,
  `GIT_CONFIG_PARAMETERS` or `GIT_ALTERNATE_OBJECT_DIRECTORIES` applies;
  `GIT_TERMINAL_PROMPT=0` and SSH's `BatchMode=yes`, so a launch from a
  terminal never waits on it, but for git a person started (Prompts,
  below);
- `GIT_DIR` set explicitly and no worktree;
- `GIT_CONFIG_NOSYSTEM=1`, and `GIT_CONFIG_GLOBAL` naming a file td-agent
  writes, holding only the identity and credential-helper lines copied
  from the human's own global configuration, and nothing else of their
  configuration applies;
- `-c core.hooksPath=` an empty directory td-agent owns,
  `-c core.fsmonitor=false`, `-c protocol.allow=never` with
  `protocol.https.allow` and `protocol.ssh.allow` set to `always`, and
  `protocol.file.allow` too for a local repository's fetch and push
  alone (§7, Local repositories),
  `-c submodule.recurse=false`, `-c fetch.recurseSubmodules=false`,
  `-c push.recurseSubmodules=no`, `-c http.followRedirects=false`,
  `-c core.attributesFile=/dev/null`, and `GIT_NO_REPLACE_OBJECTS=1`;
- the remote URL taken from td-agent's record of the admitted remote,
  never from a file a jail can write; ref names checked and placed after
  `--end-of-options`.

**Prompts.** A key with a passphrase, or a password a credential helper
does not hold, would leave a batch fetch or push failing with nothing
asked. git a person is there for may therefore ask: a repository
template's preparation, which the person's new conversation asks for,
and a push the person allowed on its card. A push a rule or the
classifier allowed stays batch, as do a background fetch, a model's
`git_fetch` and staging a push: nothing a person did just then asked for
them, the model chooses when a push is called, and a window opening
unasked is one a person could answer without knowing why. Staging
fetches before anyone decides, so when its batch fetch fails it is
checked against the store as last fetched instead, and says why; such a
push is the person's on its card whatever a rule or the classifier would
say, the card giving the reason, so the push that then asks has them
there. The remote refuses it should its branch have moved since: an
unforced push must fast-forward, and a forced one leases the tip the
person saw.

Such git asks through td-pinentry (td-pinentry/DESIGN.md, Askpass),
found once at the window's start: beside td-agent's executable, links
resolved, or, for an executable in `PREFIX/lib/td` as td-net launches
the `./install-apps` layout, in `PREFIX/bin`, where `./install-apps`
puts td-pinentry; when it is an executable file and td-agent has a
Wayland display. It is a host's: td-pinentry refuses to run on td itself
(its Trust position). Their git is given `GIT_ASKPASS` and `SSH_ASKPASS`
naming it, `SSH_ASKPASS_REQUIRE=force` (OpenSSH 8.4 or later; an older
ssh ignores it and wants a `DISPLAY` td-agent does not pass, so stays
without a prompt), the display, and, after the fixed shape's settings,
so replacing them, `credential.interactive=true` and an ssh command
without `BatchMode`; `GIT_TERMINAL_PROMPT=0` stays, since git asks its
askpass first and td-agent has no terminal. The secret goes from
td-pinentry's window to git or ssh; td-agent, the model and the
transcript never see it. The store thread runs one git at a time, so
while td-pinentry's window waits every other preparation, fetch and push
waits behind it, up to the git's own time limit. A local repository's
receive hooks, which run as the person (Local repositories), inherit the
askpass variables, so an ssh they run may ask too. Without td-pinentry
or a display, the person's git stays batch, and a failure whose words
show a prompt refused (git's "terminal prompts disabled" or "could not
read", ssh's "Permission denied (publickey" or "Host key verification
failed") adds that td-pinentry, which `./install-apps` installs on a
host, would have asked, and that td has no prompt for git: there a
remote needs a credential that asks nothing (an ssh key without a
passphrase, or a stored https credential). The card's environment on td
holds no ssh agent either (td-authd/DESIGN.md, request `0c`). An askpass
the person set in td-agent's own environment is not used: td-agent's git
keeps only the variables above, where td-review keeps the person's.

**Prompts.** `git::Prompt::here` finds td-pinentry and the
display; `Worker::asking` is the worker for a person's git, which
`Service` uses for `Job::Prepare` and for a `Job::Push` whose
`git::Push::asks` is set, which the conversation sets, through
`Up::Push`'s `asks`, for a push allowed on its card alone;
`Worker::stage` answers a failed fetch as `Staged::stale`, at most 1
KiB, which makes the push the person's; and `Worker::unasked` adds the
note to an asking worker's failure with no prompt when its words show a
prompt refused.

**Commits** are made in the jail, by the model's own `git commit` through
`shell`, under the read-only configuration of §8.

**Pushing** is the `git_push {worktree, remote_branch?, force?}` tool, and
an approval of it is bound to immutable values:

1. A maintenance instance resolves the worktree's current `HEAD` to a
   commit id and exports the commits from the base to it as a pack over
   its pipe, including after a branch switch, rename or detached checkout.
   The recorded branch remains the default remote destination;
   `remote_branch` overrides that destination, never the source commit.
2. The git worker imports the pack into the publish repository with
   `index-pack --strict --max-input-size`, the pipe's frames bounded too,
   so the objects are checked and nothing but objects crosses;
   jail-written refs, reflogs and replace refs never do. The input bound
   limits the compressed pack only: until §8's limits land, a hostile
   pack can make the import use memory in proportion to what it inflates
   to, and the import is the first of the git worker's children to take a
   memory limit of its own when they do.
3. It computes the evidence there, outside the jail, against the
   merge-base with the remote's current tip as well as the base: the
   commit subjects, the paths changed with their line counts, every
   binary file the push carries, and a deterministic scan for credential
   shapes (private keys, tokens of the common forges and clouds) over
   every commit object as it is stored, headers and full message, every
   new tree's names, every new file's whole text for private-key armour,
   and every commit's own diff, not only the overall difference, so a
   secret added in one commit and removed in a later one is still found.
   The diff runs with `--text --no-textconv --no-ext-diff` and attributes
   taken from an empty tree, so a commit's own `.gitattributes` cannot
   hide content from the scan; a binary file the push carries, in any of
   its commits, counts as a scan match.
4. The approval (§11) names the commit id, the admitted remote, and the
   destination `refs/heads/<branch>`, the branch validated and never
   starting with `+`, `:` or `-`; a force push names the remote's current
   id as the expected old value.
5. The git worker pushes exactly `<id>:refs/heads/<branch>` from the
   publish repository with the human's credentials, with
   `--force-with-lease` carrying that expected id when forced, and returns
   the result, including the remote's message, to the model.

A push to a protected branch (those configured in `protected_branches`,
`main` and `master` by default, and every base the workspace tracks on
that remote), a force push, and any push whose scan matched always go to
the human. Another push is the classifier's in `auto` mode and the
human's in `ask` mode. The tool pushes only `refs/heads/`, so branch
deletion and tags are not expressible through it.

**Fetching** is `git_fetch {worktree, refs?}`. The optional list names up to
16 additional literal branches or full refs on that worktree's admitted remote.
`refs/heads/foo` normalizes to `foo`; other full refs (tags, pull-request refs)
are fetched into a private store namespace and must peel to commits. The
conversation exposes branches as `refs/remotes/origin/<branch>` and other
refs as `refs/td-agent/fetched/<full-ref>` without
changing its branch or files. Missing full refs fail the request rather than
publishing cached values. Ordinary background fetches still track template
bases only. Literal template branch names keep branch semantics, including
names beginning `refs/`. Internal non-head keys carry a colon prefix (illegal
in branch names), validated at the window and maintenance boundaries. Tracking
accepts up to 48 updates (32 bases plus 16 explicit refs) in one transaction.
Remote admission and local-remote exclusion are unchanged.

The tool is, a repository workspace's tool:
an immediate store fetch and remote-tracking update for that workspace,
which moves data in from an admitted remote and needs no approval. It is
the only fetch a model asks for; the background fetch of §7 does the
rest.

**Object lifetime.** Workspace and publish repositories borrow the
store's objects, and store gc cannot see their refs, so the store never
prunes while any workspace exists: its gc repacks with unreachable
objects kept. The snapshot refs an older td-agent left under
`refs/td-agent/snapshots/` in a workspace repository (§12) are refs, so
any gc keeps what they reach, until the workspace is removed.

A repository workspace's history is therefore the agent's to make and the
human's, or the classifier's, to publish, as in td's own workflow, where a
pushed branch is the submission.

**The store.** The git worker's outside half is `src/git.rs`. A remote
parses as `https://host[:port]/path`,
`ssh://[user@]host[:port]/path` or the scp-like `[user@]host:path`;
every other transport, a relative path, credentials in an https URL, a
query, an empty, `.`, `..` or option-like path segment, and a user or
host that could be read as an option are refused by name, the host
lower-cased and a default port dropped; an IPv6 literal is refused. An
scp-like path relative to the login's home keeps that form, since an
`ssh://` URL cannot spell it, and is a different remote from the
absolute one. A `remotes` entry is a remote, admitting that one (its
transport, user, host, port and path, a final `.git` aside), or
`host[/prefix]`, admitting every https or ssh remote on that host, on
any port and as any ssh user, whose path starts with the prefix's whole
segments, a final `.git` aside, the path written relative to the ssh
login's home or absolute alike. A branch or base is checked as `git
check-ref-format --branch` would and may not start with `-`, `+`, `:` or
`/`. The store for a remote is `store/<host>-<path>-<digest>.git`, its
host and path made one file name and a 64-bit FNV digest of everything
naming the repository fetched, a final `.git` included, appended. The
store records that text in `td-agent-remote` before anything else,
written whole, and is refused to any other remote, so a collided digest
fails rather than shares; it is then made with `init --bare`, again
whenever it lacks its `HEAD`, and holds no remote configuration. A fetch
names td-agent's record of the URL after `--end-of-options` with
`+refs/heads/*:refs/heads/*`, `--prune`, `--no-tags`,
`--no-write-fetch-head` and `--no-auto-maintenance`. The fixed shape
adds `gc.auto=0` and `maintenance.auto=false`, since workspaces borrow
the store's objects; `credential.interactive=false`; and the stall
bounds, https below a kilobyte a second for a minute and ssh in
BatchMode that cannot connect in 30 seconds or whose server stops
answering for a minute. A fetch is killed after an hour and any other
git after two minutes; git's standard error is read to its end, so a
chatty helper never ends a good fetch on a closed pipe. Once git has
exited its answer is all it wrote, found by the mark of `shell` (§12),
and what its pipes gave within a second more, though a helper it left
behind still holds them. If the mark has not passed by git's time the run
fails as timed out, since the answer may be cut. Desktop source lookups use a
separate read-only command shape. Run the image's `/bin/git` at `/`
with a cleared environment and fixed `GIT_DIR` and safe directory
`/var/lib/td-admin/repository.git` (td-update/ADMIN.md). Ignore
system and user configuration, hooks, replacement objects, filesystem
monitors and external attributes. Disable protocols, lazy fetch,
submodule recursion, text conversion and optional locks. Only inspect
commit type, resolve local main, search literal text or list and read
a regular blob by object ID. Stop metadata checks at two seconds
and each lookup command at eight. The broker uses the git worker’s
bounded process runner. Every other outside git, the
configuration copy and `init` included, runs in td-agent's worker
directory with discovery stopped there. `HOME` is kept, so the human's
`~/.ssh/config` and `~/.netrc` apply to the fetch as they do to the
human's own. The global file is rewritten at the worker's start, and put
in place whole, through git's own `config --file` writer from the
human's `user.name`, `user.email` and `credential.helper`,
`credential.username` and `credential.useHttpPath`, each also per URL,
read with `GIT_CONFIG_NOSYSTEM` and includes followed (`XDG_CONFIG_HOME`
is kept to find it). A base resolves to its commit with `rev-parse
--verify`, and a file is read from that commit by listing its literal
path with `ls-tree` and reading the listed blob: a tree, a link, a
submodule or a missing path is none, and one past 64 KiB refused. The
project instructions are `AGENTS.md`, else `CLAUDE.md`, at the commit's
top.

**Fetching.** A conversation's tools come in
three kits: its own, a workspace's beside them, and a repository
workspace's beside both, which holds `git_fetch {worktree}`, the
worktree's absolute path as the environment names it. The call is
refused, asking nothing, for a path that is not one of the workspace's
worktrees, one not yet prepared, and a workspace gone with its archive.
Otherwise the conversation sends the window `refetch`, naming the call,
the worktree's remote and every base of that remote the workspace names,
and waits for as long as the fetch takes, as a preparation does, so a
conversation no one interrupts waits on a hung fetch until the git
worker's own bound; an interrupt ends the wait and the turn, and the
result says the window may still finish the fetch. The window admits it
as it admits a preparation's fetch (the conversation's own record names
the remote and bases, and the configuration admits the remote) and
queues it on the store thread, where it goes before any queued
background fetch, as a preparation does. The answer, `refetched`,
carries each base's commit or why it has none, or why nothing was
fetched; the window also learns the bases' new commits and tells every
conversation of the remote, as after a background fetch, so a background
fetch's diagnostics are not this one's. The conversation drops what the
window told it of the remote's bases meanwhile, which is older and would
move them back (the window tells this fetch's after its answer), then
sets every base found as its remote-tracking ref in every worktree of
the remote, whether or not the record says it moved, since the jail may
have moved or deleted one, in a maintenance instance as a background
fetch's news does, and records it; its result says, for each base, where
`origin/<base>` is and whether it moved, or that it was not found
upstream, or that the refs could not be set, and logs no news of its
own; refs it could not set are tried again, and said to the human, when
the window next tells the bases. It changes no branch, file or ref
outside `refs/remotes/`, so it needs no approval
(§11), and nothing bounds how often a model asks for it; an asked fetch
goes before queued background fetches, so many conversations asking at
once can hold those back.

**Export and import.** A maintenance
instance's `export-revision` task resolves the checkout's revision to a
commit with `rev-parse --verify`, and runs `pack-objects --stdout --revs`
over that immutable commit and not the base, a commit of the store. A
push captures `HEAD`; a `/review` (§15) names its revision. Every object
added since the base goes, and one the store already has may too. The
recorded branch does not select the source. Its output is
streamed as it comes, never held whole: a few pieces read ahead of the
channel at most, so a slow reader holds git back, and once git exits its
pipes are read for as long as its standard output still comes, a second
without it ending them. It goes in frames on the instance's channel:
pack frames, then the answer frame, its one line as every task's and no
longer, with nothing allowed after it, each read of the channel given
only what is left of the deadline. The conversation process writes the
pack frames to a file it makes new, after the instance's spec is checked
and in a directory no jail can write, refusing one already there, at
most `MAX_PACK`, 128 MiB, and removes the file when the export fails.
The git worker makes a workspace repository's publish repository,
`publish/<name>/<repo>.git` beside its `ws/` one, with `init --bare` in
the fixed shape, its objects borrowing the store's by an `alternates`
file written whole; it is never mounted into any jail and holds no ref.
It imports the file with `index-pack --strict --max-input-size`, which
refuses a malformed object and an object naming one neither the pack nor
the store has, and then requires the exported commit to be a commit
there.

**Evidence and scan.** A push's evidence is computed in its publish
repository once the export is imported. What the push carries is what `rev-list
--objects` names from the exported commit, not reachable from the base
or, when the remote branch is there, from its tip, both commits of the
store. The scan reads it in two passes, each at most 512 MiB, streamed.
The first reads those objects as `cat-file --batch` says them, as they
are stored: every commit whole, its headers (authors, signatures, any
extra header) and its message in whatever bytes it holds, so no encoding
header or rendering hides one; every tree whole, so a file's name is
read as its bytes, never as git quotes it; and every file's whole text
for private-key armour alone, so a key's file whose change lies far from
its armour is still found. A file git would call binary, a NUL in its
first 8000 bytes, is listed, in whichever commit it came and though a
later one removes it, so UTF-16 and a text file overwritten as binary
are listed too. The commits are named from these objects, newest first
by id and the first line of the message, 200 at most and the rest
counted. The second pass reads every commit's own diff, a merge's
against its first parent, with `--text --no-textconv --no-ext-diff
--no-renames` and `--attr-source` naming the empty tree, so no
`.gitattributes` a commit carries applies. In it a hunk's header says
how many of the following lines are the file's, so those are told from
headers by counting, never by how they look; of a file's lines only the
added ones are scanned, read without their NULs as well, as UTF-16 is,
so a token already public in the base is not found again when its file
changes; every header line is scanned. A line longer than 64 KiB is
scanned in pieces that overlap by 512 bytes and one byte of context, a
shape whose length is bounded and that runs to a piece's end left to the
next piece. The paths, at most 500 and the rest counted, are changed
from the commit's merge-base with the tip, or from the base, each with
its lines added and removed or as binary. The shapes (`scan.rs`) are a
fixed list matched by hand: private-key armour, PGP's and PuTTY's
included, and the tokens of GitHub, GitLab, AWS, Google, Slack,
OpenRouter, Anthropic, OpenAI, Stripe, npm, PyPI, crates.io and Hugging
Face by prefix, the characters that may follow and their count, each run
counted no further than decides it. Only the short prefixes, which sit
inside ordinary words, count where a word starts alone; a Slack token's
first part is a number. A match is named by its kind, its commit and its
path, never its text, a name in a tree or a file's armour by its path
alone, at most 50 and the rest counted; output past a pass's bound is a
match of its own. The evidence is clean when nothing matched and the
push carries no binary file.

**Staging and the push.** `Worker::stage` fetches the remote's store, so the branch's tip is the
remote's as of that fetch, absent when the remote has no such branch
(or, when the fetch fails, as last fetched: Prompts);
makes the publish repository over the store if need be; imports the
pack, which must hold the exported commit; and computes the evidence
against that tip. `Worker::push` pushes exactly
`<id>:refs/heads/<branch>` from the publish repository with the human's
credentials in the fixed shape, its hooks path empty, with `--porcelain
--no-verify --no-signed --no-follow-tags --no-recurse-submodules
--no-atomic`, then `--end-of-options` before the remote's URL and the
refspec. Before git runs, the id and a forced push's expected id must be
full object ids other than the null id, which git reads as a deletion,
the id must name a commit, not a tag or a tree the store's objects hold,
and the branch must be one `branch_name` admits, which refuses `+`, `:`
and `-` at its start, and not begin `refs/`. A forced push carries
`--force-with-lease=refs/heads/<branch>:<expected>`, so it lands only
while the remote still names the id the human saw; an unforced one is a
fast-forward or the remote refuses it. A branch absent when the push was
staged has no id to expect, so a forced push to it is sent unforced: one
made meanwhile can then only be fast-forwarded. The answer, on success
or refusal, is git's status line and the first 4 KiB of what git and the
remote said on standard error, a credential helper's or ssh's words
included, made visible; an exit of 1 is the remote's refusal, any other
a failure to push.

**The push's wiring.** A conversation process
asks the window to stage a push with `Up::Stage` (its call, the
worktree's id, the exported commit, the base it was exported from, and
the branch) and to send one with `Up::Push` (its call, the worktree's
id, the commit, the branch, and the id a forced push expects), answered
with `Down::Staged` (the remote branch's tip and the evidence, or why
not) and `Down::Pushed` (what git and the remote said, or why not). The
window answers only for a worktree its own record of that conversation's
workspace names, admits that worktree's remote as a fetch is admitted,
and derives the rest itself: the publish repository,
`publish/<name>/<repo>.git` beside the workspace repository under `ws/`,
and the export's pack, `push.pack` in the conversation's own directory,
which no jail can write; the conversation process names neither. It
stages one push per conversation at a time, since a stage is a fetch, an
import and a scan run ahead of queued background fetches, and keeps what
it staged: a push it sends must be that one, the same worktree, commit
and branch, sent once, and forced only against the tip it was staged at.
The record ends with the process that asked: a new process, or one
restarted or failed, finds none, and a stage still running when it ended
is kept, matching no push and holding off another stage, until its
answer comes. The worker refuses a base the remote's store does not
hold, so a commit the pack brought cannot hide those before it from the
evidence, and a branch that names a ref. Both go to the store thread,
which runs them ahead of queued background fetches, as it runs a
preparation and a `git_fetch`, and answers the conversation and call
that asked. So that the evidence crosses in one frame, every subject and
path it names is made visible and cut to 256 bytes where a character
ends, an ellipsis saying so (a kind is one of the scanner's own short
names), though matches and binary files are told apart by their whole
paths, a match by a hash of it keyed afresh each scan and carried from
the objects' pass to the diffs', so none is counted twice: escaped, the
largest evidence is under 1 MiB, and a frame whose lists pass the
evidence's bounds is refused. `publish()` makes `objects/info` itself
before writing the alternates, so a stage that loses a race to make the
repository does not fail on it.

**`git_push`.** A repository workspace's kit
holds `git_push {worktree, remote_branch?, force?}` beside `git_fetch`,
refused, asking nothing, as `git_fetch` is, and also for a branch
`push_branch` refuses, the recorded branch when none is named, and for
a base whose commit upstream the conversation has not recorded yet. The
conversation exports the checkout's current HEAD from that recorded commit,
the store's, in a maintenance instance, to `push.pack` in its own
directory, a pack an earlier push left removed first; sends the window
`Up::Stage`, and removes the pack once it is answered, as the worker has
imported it or failed to. The card names the commit,
`refs/heads/<branch>` and the remote, a line each, a branch past 255
bytes and a remote whose visible URL is past 1024 refused so that each
shows whole; whether the branch is new, must fast-forward, or is forced,
replacing the tip it was staged against; the merge base; every match the
scan kept and the count of the rest; and then the binary files, the
commits and the files changed with the lines added and removed over all
of them, at most 40 lines each and the rest counted, so every part
shows. Its first line says why it is asked when the push is to a
protected branch (§9, Pushing), forced against a tip the remote has, or
the scan matched, a binary file counting. Every other push is the
person's in `ask` mode and the classifier's in `auto` mode
("The classifier for pushes"), and the person's rules come
first ("Rules for pushes"). Allowed and not
interrupted, the conversation sends `Up::Push` with the commit, the
branch and, when forced against a tip, that tip as the lease; to a
branch the remote does not have, a forced push is a plain one. The model
is told what git and the remote said, or why the push failed; an
interrupt or a closed window while it waits says the push may still
reach the remote. The export runs in the conversation process, as a
preparation's checkout does, for at most twelve minutes in all, and an
interrupt said meanwhile is heard when it ends, before anything is
staged.

**The classifier for pushes.** The table's push
row is the classifier's second: in `auto` mode a push with no reason to
ask, to a branch not protected, not forced against a tip, its scan
clean, goes to both stages, unless it is the third same call in a row or
the person's rules could not be read, which go to the person as a
crossing's do. The state is a crossing's but for three things: `policy`
also names the protected branches (§9, Pushing); an `evidence` field,
after `project` and before `action`, holds what td-agent computed
outside the jail, every value a string: the commits and files changed,
counted with those past the evidence's lists, the lines added and
removed over every file changed, listed or not (`Evidence::lines`), the
binary files, and the scan, `nothing found, all of it read`; and the
action, kind `push`, names the source and its `remote`, one of the
source's own, and no receiver, its detail td-agent's
(`classifier::pushed`): the commit, the remote, and whether the branch
is new there or fast-forwards from its tip. The branch's name, the
commits' subjects and the paths changed are the model's and go to
`untrusted`, each cut as its other fields are. Jev's `discloses`
question and the reasoning stage's policy text say that a push to one of
the source's own remotes is not by itself a disclosure, and the policy
text says when a push matches the person's request. Both allowing, the
push goes with no card, its approval logged `by` `classifier`; otherwise
the verdict is logged `ask`, counted by the breaker, and the card says
why with Jev's probabilities. A policy that came while the classifier
was asked is heard before its verdict is taken: out of `auto` mode then,
the verdict is neither logged nor counted and the push goes to a card;
and one heard after the verdict, just before the push, sends a push the
classifier allowed to a card too. `td-agent/calibration/pushes.json` is
the shipped set of pushes, held to the push's state in shape, its detail
to `classifier::pushed`, and its calls to end with `git_push`; `td-agent
calibrate` takes it as it takes the crossings.

**Rules for pushes.** A rule may name
`git_push` with no words, a remote, or a remote and a branch: `allow
git_push git@example.org:a/td.git agent`. The remote is checked as a
template's is and kept as td-agent records it (`git::Remote::url`), so
`git@Example.org:/a/td.git` reads back as
`ssh://git@example.org/a/td.git`, and it names a push's remote as an
exact admission does, with or without a final `.git` (§7); the branch is
one `git_push` could name. A repository's `.td-agent/rules` may deny or
ask a push too. A push is judged in §11's order (`rules::judge_push`): a
deny that names it refuses it, before anything is exported or staged,
and again at the card should one have come since; then an ask that names
it, or a rules file not read, puts it on a card; then a protected
branch, a force against a tip, a scan match or a third same call in a
row keep it the person's whatever an allow says; then one of the
person's allows lets it go with no card, its approval logged `by`
`rule`; else the table, the classifier's in `auto` mode. A shell rule is
never a push's, nor a push's a shell call's. A push card offers "always"
for `git_push <remote> <branch>`, an allow only when nothing keeps the
push the person's and no rule or unread file asked for the card, a deny
always; the person's rules file not read offers none. A policy taken
after a push was allowed, before it is sent, judges it again: a deny
refuses it whoever allowed it, and a rule's or the classifier's allow
may go to a card, the person's own holding. `protected_branches` is
read: a list of at most 64 branch names, each once, which replaces
`main` and `master`, so an empty list leaves only the bases protected,
crossing to the conversation in its configuration (`config::Client`); a
workspace's bases on the remote are protected whatever it says. A
removed repository workspace's publish repositories go with it, renamed
out of the way as its repositories are (`removal::doom`), and a start
sweeps what a crash left in `publish/` as in `ws/`.

**Local repositories.** `git::Transport::Local` is a remote
with no host, user or port, its path in `segments`: `Remote::parse`
takes `/<path>` or `file:///<path>`, a `file://` URL with a host
refused, and `url()` gives `file:///<path>`; its store is
`store/local-<path>-<digest>.git`; an exact admission compares its path
whole, `.git` and all, and a prefix never admits it. The worker's
`fetch` and `push` add `protocol.file.allow=always` for it alone
(`Worker::over`); git as it runs for any other remote still refuses the
file transport. The window checks it in `admitted`, which every
preparation, `git_fetch`, stage and push passes, and before each
background fetch (`window::local_remote`), with
`workspace::local_repository`, which holds §7's rules: the git directory
found without following a link, its configuration's names listed by `git
config --file <config> --no-includes --null --name-only --list`, run
with nothing of the human's configuration and no environment but `PATH`,
which reads the file and runs nothing, and every hook canonicalized;
each place refused by `Places` as a read-only grant would be and, by
path and through `mount_refusal`, by any directory workspace of any
conversation, archived ones included, or shared directory.
`Places::locals` holds the admitted local repositories, read with the
remotes before any shared directory is admitted and added to as a card
admits one, so `admit_directory` and `admit_shared` refuse what would
reach them; `local_repository` sets them aside for the repository it
checks. A background fetch refused is said once while it stands
(`trouble`). The admission card says, when it asks about a local
repository, that its hooks and configuration run as the human on a push
and that it is fetched and pushed only while nothing reaches it. The
tests' own file-transport remote, which only tests could make, is gone:
they use a local repository as any build does.

## 10. Network policy

Development commands share the host network namespace. Shell, grep, sed,
file-tool instances and MCP servers use the `profile=development` workspace
spec. TCP, UDP, localhost, LAN connections and Unix sockets reachable through
admitted filesystem paths are available without a proxy or destination
approval. The launcher binds the host's resolved `/etc/resolv.conf` read-only.
No privileged helper, host networking setup or cgroup delegation is required.

This is filesystem and process confinement, not network isolation. A host
service reachable through loopback, an abstract Unix socket or an admitted
pathname socket may provide authority beyond the filesystem grants. Commands
may transmit workspace contents. Shell/MCP tool approval still decides whether
the operation runs; network rules do not inspect its subsequent connections.

The `network`, template `network`, `network_allowlist` and `network` rules
now apply only to `web_fetch`, whose requests use the fetch service. Its
`off`, `allowlist` and `open` meanings remain unchanged: off refuses the tool,
allowlist decides unlisted destinations through the approval engine, and open
admits public destinations. The fetch service still refuses private and host
addresses. The status row labels these settings `web`; the template dialog
labels them `Web fetch`. The model's environment explicitly distinguishes
host networking for commands from the web-fetch policy.

Review and Git maintenance instances retain their isolated network namespace
and stricter workspace socket filter. They never select the development
profile. The low-level proxy protocol remains available to isolated diagnostic
fixtures; ordinary workspace execution no longer starts or connects a proxy.

The live `td-jail/tests/development_launch.rs` fixture connects from an
instance to a real host-loopback listener, compares network namespace identity,
opens Unix stream and datagram sockets, checks read-only resolver configuration,
and proves an ungranted host file is absent. Run `cargo test --manifest-path td-jail/Cargo.toml --test development_launch
-- --ignored`. The fixture places its grants under Cargo's target directory,
which must be outside the jail's reserved trees (including `/tmp`). Existing isolated-profile tests retain their socket and
network-isolation assertions.

## 11. Approval

The tier an action gets is decided by which boundary it crosses. It is never
decided by the acting model's own claim about its risk; a self-assessed
flag lets injected text lower its own bar.

| Action | `ask` mode | `auto` mode |
|---|---|---|
| reads, grep, glob, todo, question, git_fetch | run | run |
| listing, reading, waiting on and killing own background processes | run | run |
| history of its own conversation; `conversations` | run | run |
| file edits, sed, shell (background and local commits included) inside the jail | human | run |
| an MCP server's tool (§12, MCP servers), whatever it claims of itself | human | run |
| reading or messaging another conversation (§3) | human | classifier |
| `schedule` | human | human |
| `schedules`, `cancel_schedule` of the schedules delivering to it | run | run |
| `skill`, the person's own files | run | run |
| `system_status`, where the template turns the system view on | run | run |
| `web_fetch` to a destination on its allowlist | run | run |
| `web_fetch` to another destination, policy `allowlist` | human | classifier |
| git_push, unprotected branch, no force, clean scan | human | classifier |
| git_push to a protected branch, forced, or a scan match | human | human |
| `request_directory`, read-only | human | human |
| `request_directory`, read-write | human | human |
| network policy `open`, shared directories, limits, remotes, rules, modes | human | human |
| `host_shell` (only when configured) | human | human |
| in an unconfined workspace: a command, or a file tool reaching outside its roots (§8) | human | classifier |
| the desktop prompt's `run_command` (§2, "Desktop questions") | human | classifier |

Creating a conversation and its workspace from a template, and manual
archiving and deletion, are the human's own acts (§7). Automatic
retention is the broker's. Neither is available to the model, so the
table has no row for them. Admitting a template's remote and confirming
what removing a workspace would lose are the human's cards there. A
crossing between conversations takes the classifier in `auto` mode and
may have an "always" answer (§3).

**Order.** Deny rules first, and they always win. Then ask rules, the
human's and the workspace's. Then the human-only rows, which no rule can
lower. Then a repeated call, the person's. Then the human's allow rules
and "Allow all". Then the table.

**A card holds its conversation, not the window.** While a tool's card waits,
`F10` or a press on the menu bar or the list sets it aside, undecided, as the
window losing the keyboard does, and it comes back, settling again, once nothing
else is in the way. So the menus, Quit among them, and another conversation stay
reachable; its own conversation's transcript and composer wait for the answer.

**Allow all.** The person may let everything the table or a workspace
being unconfined would ask of them run with no card in one conversation,
whatever the mode and with no classifier, by `Allow all in this
conversation` on a card that has rules to propose but no allow to offer, an
unconfined workspace's among them and a connection's not, or Conversation > the
same, for any other,
which turns it off too. It is `allow all <conversation>` under `[conversations]` in the
human's rules, so it lasts until turned off, a card waiting in that
conversation is released when it comes, and it goes with the conversation.
Its calls are logged `by` `rule` with that reason, and the status row says
`all allowed`. Deny and ask rules, the human-only rows (a protected or
forced push or one a scan matched, `request_directory`, a network policy,
`host_shell`, and the like), a repeated call, a crossing and a connection's card
(§10) still stop. It is one conversation's and no other's; a `task` sub-agent
works inside that conversation, so it is that sub-agent's too. With the rules
unread there is none. Only the window's own keyboard or pointer gives it,
as Auto mode's item does: a card answered through the control socket answers
that call. A far window gives it as it gives Auto mode, as that window may answer
each call anyway. In an unconfined workspace this is a decision
that the model, and whatever text it reads, acts as the person with no one
asked.

**Rules.** A rule names a tool and, for `shell`, an argv prefix matched
against every pipeline element and every `&&`, `||` and `;` segment of
the parsed command; for network, a host and port; for `git_push`, a
remote and branch; for `mcp`, a template's server and one of its tools
(§12, MCP servers). A rule never matches the raw string. Shell rules are
syntactic, so they are not a boundary; the jail is. The matcher treats
this exact set as opaque: a command it cannot split; a function
definition; an `alias` or `trap`; a leading `NAME=value` assignment;
`sh`, `bash`, `dash`, `zsh`, `ksh`, `fish` or `td-sh` given `-c`, alone
or clustered (`-lc`); `busybox` with any applet; `eval`, `exec`,
`command`, `builtin`, `.`, `source`, `env`, `xargs`, `nohup`, `nice`,
`ionice`, `taskset`, `chrt`, `setsid`, `stdbuf`, `flock`, `time`,
`timeout`, `unshare`, `chroot`, `nsenter`, `sudo`, `doas`, `su`,
`script`, `watch`, `strace`, `setpriv`, `prlimit`, `systemd-run`,
`bwrap` and `parallel` as command words; `find` with `-exec`,
`-execdir`, `-ok` or `-okdir`; `git` with `-c`, `-C`, `--config-env`,
`--exec-path`, `--git-dir`, `--work-tree` or `--namespace`; command or
process substitution; and backticks. The list is reviewed code and stays
closed; a wrapper it does not name is not opaque, which is one more
reason a deny rule is only advisory.
Accordingly:

- an allow rule never matches a command containing an opaque construct;
- a deny rule is advisory, and says so where it is made. When any shell
  deny rule exists, a command containing an opaque construct goes to the
  human in either mode rather than running.

Beyond that set, an allow rule for an interpreter or build tool (`make`,
`cargo test`, `python`) is inherently broad, since what it runs is
workspace code; the card that writes such a rule says so. A hostile
workspace's deny and ask rules can make every command reach the human,
which costs attention but never safety; the workspace card lists them.

Allow rules come only from the human, written by a card's "always"
actions. A deny written by "always deny" applies, at the human's choice
on the card, to this workspace or to every workspace, present and future,
so that no conversation sheds it by working in a new workspace. A
repository's own `.td-agent/rules`, read from the base commit (§7), may add
deny and ask rules and nothing else, so a hostile checkout can narrow what
runs but never widen it. A boundary the human states ("don't push")
becomes a rule through a card, not text in the transcript; a boundary
stated only in chat can be lost to compaction, and a rule cannot.

**A repository's rules.** `.td-agent/rules`
holds one rule a line: `deny` or `ask`, then a tool the tool host runs
(`read_file`, `write_file`, `edit_file`, `apply_patch`, `glob`, `grep`,
`sed` or `shell`), `git_push` or `network`, then, for `shell`, the words of an
argv prefix, parted by spaces or tabs, for `git_push` a remote and a
branch, or the remote alone
("Rules for pushes"), and for `network` a destination as an allowlist writes it,
`HOST[:PORT]`, 443 unless named, or none, which matches every
connection; an allow must name one, reaching anywhere being the `open`
policy (§10, "Crossings"). Blank
lines and lines starting with `#` are skipped. A word may not hold what
the shell would read rather than pass, or what the matcher could never
match: a quote, `\`, `$`, a backtick, `;`, `&`, `|`, `<`, `>`, a
parenthesis, `#`, a glob or brace character, a leading `~`, or a
control. The git worker reads the file at each base beside the project
instructions, at most 16 KiB and 256 rules, each commit's crossing once
and all at most 32 KiB in one answer; the conversation records them with
the instructions, each commit's counted and written once against the
same bound, and the workspace card lists them. A file not read whole
(past its bound, not UTF-8, not a regular file, or with a line refused,
an `allow` among them) is refused whole and its reason named on the card
in td-agent's own words, as is a record made before td-agent read rules;
every call that changes the workspace or runs a command then asks the
human, saying why, so a broken file narrows and never widens. A deny
refuses the call before any card, whether or not it could run yet, its
answer to the model naming the rule and its repository, and logs the
approval `by` `rule` with that reason; an ask puts the call on the
human's card once it could run, the card saying first which rule asks
and the approval logged with that reason. A deny or ask matches a
command word by its name after any `/`, so `/bin/rm` is `rm`, and one on
`git` reads past git's options before the subcommand, so `git --no-pager
push` is `git push`; an allow matches the command word as written, so
`./git` is not `git`, and a command runs on the human's allows only when
each of its segments starts with one of them, so `allow shell cargo
test` and `allow shell cargo fmt` together cover `cargo test && cargo
fmt`. Composed so, one allowed program can feed another through a pipe,
`curl ... | git apply` running on an allow for each: an allow for a
program that does what its input says means more for it. The words after
it match word for word, and a word an expansion or a glob decides (`$X`,
`*.o`, a leading `~`) matches none. Besides the set above, the matcher
treats as opaque what it reads as compound (a reserved word such as
`if`, `{` or `!`, a subshell, a here-document), a command word an
expansion decides, an append assignment `NAME+=value`, `$'…'` quoting, a
`${…}` holding more than a name, `&>` (which dash, as `sh`, reads as `&`
and `>`), `hash`, fish's `--command`, a shell given `-s` or no script,
so reading commands from its input, and a shell's or `find`'s option an
expansion decides, and an option before git's subcommand that may take
the next word as its argument: one written without `=` that the matcher
does not know to take none. The shell's joining of `\` and a newline is
undone first, and a newline after `&&`, `||` or `|` continues the
command. A command the matcher cannot see into asks while any shell deny
or ask rule exists, not only a deny. A segment of redirections alone,
such as `> notes.txt`, is kept as a segment with no words, which no rule
with words matches. A call that acts and that no allow of the human's
matches takes its workspace's mode's column
("Modes").

**The human's rules.** The human's rules are
the state directory's `rules`, read when the broker starts and whenever a
window attaches: a header,
`[everywhere]` or `[<workspace>]`, then that scope's rules one a line as
a repository's are written, an `allow` among them only under a
workspace's header; blank lines and `#` comments are skipped, and a
control character other than a tab, in a comment too, refuses the file;
at most 256 KiB and 4,096 rules. Both bound a cost and are no safety
rule: each call is judged by looking at every rule, some 4 ms at 4,096 of
them and a tenth of one at a hundred, and the file is read, some 7 ms, and
sent whole to every conversation in one frame at each change. A file past
them is an error, never read in part. A workspace's key, and so its header,
is `workspace <name>` for a repository workspace, whose forks share its
name, `directory <path>` for a directory, each byte of its path but
printable ASCII other than `%`, `[` and `]` written `%XX`, and
`conversation <id>` for a scratch one; a header of no such form refuses
the file, so a mistyped one is not a scope no workspace has. The window
sends every conversation the file whole as a numbered policy (`{"type":
"policy", "version", "rules"}`, or `"error"` for why it could not be
read), second on the socketpair after `setup` and again on every change,
and the conversation takes it at once, a turn under way or not. Until
the window has read the file, and when it cannot be read or would not
fit one frame, the policy is an error: it is said in the window, and
every conversation then asks before each call that acts. A conversation
judges its workspace's rules and the ones for every workspace with its
repositories', in the order above: a deny wins, then an ask, then the
asks for an opaque command and an unread file, then the human's allow,
which runs a call that acts with no card, its approval logged `by`
`rule` with the rule as the reason. A repeated call still goes to the
human. The cards' "always" answers write the file; the human may edit it
too, and it is read again when a window attaches.

**Card answers.** A card for a workspace's call
offers its "always" answers with what they would remember (`{"type":
"ask", ..., "always": {"allow", "rules"}}`): the tool alone, or for each
segment of a command its program and, for a program whose second word
names what it does (`git`, `cargo`, `make` and the like), that
subcommand, at most 8. It offers no allow for a command the matcher
cannot see into, a segment of redirections alone, or such a program with
no subcommand to name, nor for a word quoted with a space or tab in it,
which would read back as two, so that no allow is broader than the
program and subcommand; and none while a rule or an unread file asks,
since an allow would not run the call before them. A command the matcher
cannot split offers nothing. The card's rows run Cancel, `Always deny
here`, `Always deny everywhere`, `Always allow here`, then `Allow`, the
allows farthest from Cancel, and its last lines say what each adds, a
rule a line so that no line passes the dialog's bound, and, for an
interpreter or build tool, that an allow for it is broad. The window
adds an "always" answer to the file itself, the workspace's key taken
from the conversation's record rather than its process: below the file's
last header when that is the scope's, else under a new one at its end,
every other line kept, a rule the scope holds not added again. Only when
the file would pass its bounds (256 KiB, 4,096 rules) is it rewritten to
say the same in less: equal headers merged, a repeated rule and a shell
rule that a wider one of the same scope and effect covers left out,
comments kept. The window sends
the decision with what it remembered, which the approval's reason names
(`always: …`), and then the file to every conversation, so the card's
own call is decided by the human. One it cannot add, the file unread
say, is said in the window, and the answer holds once. A card that waits
when the policy changes is judged again: a rule that now refuses its
call, or now lets it run, withdraws it, and its approval is the rule's;
a policy taken after the decision and before the call starts is judged
too, and only a deny in it then refuses the call, the decision standing
otherwise; an allow's reason names at most three of the rules that let a
call run. Deleting a conversation takes its workspace's sections out of
the file, a scratch or repository workspace being its own; a directory's
stay, the directory being the human's.

**Crossings answered for good.** The human's
file holds a `[crossings]` section, each line `allow` or `deny`, `read`
or `message`, then the conversation that does it and the one it is done
to, by id: one operation, one way, one pair, so allowing A to read B
lets neither B read A nor A message B; a search is a read. A
conversation's crossing takes its standing answer before any card, a
deny winning, its approval the rule's; but once three messages to one
conversation have started since the human last wrote in the sender,
whether allowed, refused or decided on a card, each further one goes to
a card, so that two standing answers cannot keep two conversations
messaging each other. With no answer the card asks; with the human's
rules unread it says so and offers nothing to keep; else it asks,
offering `Always deny` and `Always allow` beside Cancel and Allow, and
no "everywhere". The window writes the answer under `[crossings]` with
the asking conversation as the one that does it, never a pair the
conversation's process names, and only for a conversation still there,
and the card's wait, and the check before the crossing runs, take a
changed policy as a tool call's do. Deleting a conversation takes every
crossing to or from it out of the file.

**Modes.** A workspace's mode is a `mode ask`
or `mode auto` line under its header in the human's rules file, the last
one counting, and the configuration's `mode` where there is none;
`[everywhere]` and `[crossings]` hold none. The window sends the
configuration's mode with each policy, and the conversation judges by
its workspace's: in `auto`, a call that acts runs with no card once no
deny, ask, unread file, repetition or allow has decided it, since each
such call runs inside the jail, its approval logged `by` `mode` with the
reason. A crossing is never the mode's: in `auto` the table gives it to
the classifier ("The classifier").
A card that waits when the workspace goes to `auto` is taken back and
its call runs, as a rule's allow would. A call the mode or a rule let
run, the person not having answered it, is judged again when a policy
comes before it starts, from the one it was judged by: a deny refuses
it, and a card goes to the person. With the human's rules unread, or no
workspace, the mode is `ask`. Only the human sets a mode: Conversation >
Auto mode in this workspace, checked while it is in `auto` and offered
only with a workspace open, writes the line, every earlier `mode` line
under that header taken out and every other line kept, and the window
sends every conversation the file again. The item asks only when td-ui's
window's own pointer or keyboard chose it, as Help > Keys shows only
then: the control socket's keys and pointer reach it and choose nothing,
and nothing of a conversation's process asks for it. The status row's
`mode` says the open conversation's workspace's mode, `ask` for a
conversation with no workspace and while the human's rules cannot be
read, and the configuration's with none open. A deleted conversation's
workspace's mode goes with its section, but a directory's, which
outlives its conversations as its rules do; the blank line before a
section that goes goes with it.

**The classifier.** The classifier decides the
one row of the table's `classifier` column that exists so far,
crossings: in `auto` mode, a crossing no standing answer, ask, deny or
unread file has decided, and that is neither repeated nor braked, goes
to both stages; a repeated one, a fourth message to one conversation
since the human last wrote (the brake applies to the classifier as to a
standing answer), and one in `ask` mode, are the human's. The state is
built by the conversation process from its log alone: the human's
messages (`User` events, never another conversation's), the workspace's
mode and the rules in force with where each comes from, and the action
with what td-agent says of it and its two sides, `source`, whose content
it carries, and `receiver`, which that content reaches (a message's
sender and receiver; a read's or a search's other conversation and this
one), each with its conversation, workspace, remotes and model.
Everything a model wrote is in the untrusted field: the message or the
query whole, the tool calls made by tool (a name td-agent has no tool by
shown as `an unknown tool`) and the `path` each named, cut at 256 bytes,
the other conversation's title and the latest four messages other
conversations sent. A payload longer than 32 KiB, which no tool takes,
is the human's, as the stages would judge a part of it. The human's
messages are kept newest first within 32 KiB, each at most 8 KiB, and
the last 64 calls are named. Project instructions are in it, as
`project`, only for a workspace the human marked trusted
("The trust mark", below). Auto mode asks Jev whatever `data_collection` says,
which is for a conversation's own requests: Jev is in beta from a single provider
that `deny` would leave out, so auto mode, the default, sends it the state, the
person's messages among them, and `ask` mode does not. It is asked only when `base_url` ends
in `/v1`, and the models list, or for Jev, which it leaves out, Jev's
endpoints listing, prices `classifier_fast_model` while a cost limit is
set, and prices nothing of its output, which its reservation does not
cover; otherwise it is unavailable, and while `jev_required` the action
goes to the human with nothing asked. The reasoning stage is a chat
completion of `classifier_model` with `prompt/classifier.txt`, or the person's
own (§13), as its system message, `prompt/classifier-unconfined.txt` for an
unconfined workspace's call (§8), and the state as its user message, `max_tokens` 4,096
or the model's largest completion (§5, "Output limits"),
`provider` as any request's. Both requests are reserved together against
the day, the turn's and the conversation's limits, logged as `Request`
events of purpose `classify` with their whole bodies, sent at once,
Jev's on a thread of its own, and settled as a title request's is, Jev
charged by its reported cost, or by its input tokens alone; neither can
be interrupted while it runs. Jev's answers are read strictly, a
probability outside 0 to 1 being no answer, and allow when `request` is
`matches` and both its probability and that of not disclosing reach the
threshold. The reasoning stage's answer is one JSON object with a
`verdict` and a `reason`; a fence or prose around it is no answer. When
both allow, the crossing runs, its approval logged `by` `classifier`
with Jev's probabilities and both stages' words as the reason, once the
decision holds: a policy that came after the one the crossing was judged
by, one taken while the classifier waited included, has it judged again,
a deny refusing it. Otherwise the classifier's verdict is logged as an
approval of outcome `ask` `by` `classifier`, and the card says why, with
Jev's probabilities when it answered; the human's answer is logged after
it. A card waiting on a crossing is not taken back when its workspace
goes to `auto`. The status row says `classifier without Jev` beside the
mode while `jev_required` is `false`. `jev_threshold` is shipped as
0.775, as the calibration chose it ("The calibration", below).

**The circuit breaker.** An unconfined workspace has none: the person chose to
be reached only for what the classifier refuses, each refusal is their card, and
the next call is the classifier's again. Elsewhere the breaker counts the
classifier's verdicts, the approvals logged `by` `classifier`, in the
conversation's own log: a classifier that was not asked, for want of a
key, Jev while required, a price or room under a limit, gives no
verdict, logs none and is not counted, so a workspace whose classifier
cannot run is not dropped for it; one that was asked and failed, a
stage's outage included, did not allow and is counted. After a verdict
that did not allow, three such since the classifier's last allow, or
twenty in all, counted since the breaker last tripped, trip it; the
human's answers on the cards neither break the run nor count. Tripping
logs a notice that says why and that only the human puts the workspace
back in `auto`, which also marks where the count starts again; no other
notice starts as it does, none carrying model text. The conversation
then judges as in `ask` mode until a policy the window read puts its
workspace in `ask`, and asks the window, with `Up::Brake`, to put it
there, which the window writes to the human's rules file as the menu
does and says so; when it cannot write it, it says that and puts the
workspace in `ask` in every policy it sends, a conversation started
again included, until the human chooses its mode or the window is
started again; the hold is in its memory, not the file it could not
write, and a hold it cannot apply leaves every conversation's rules
unread, so every call asks. The window takes nothing else from it. The
count is one conversation's: a directory workspace's other conversations
keep their own, so twenty is counted per conversation, not per
workspace, until the window keeps the counts.

**The trust mark.** A repository workspace's
trust mark is a `trust` line in its section of the human's rules file,
the SHA-256 of its project instructions as the model is given them in
its prefix (§13), every worktree's together; it is refused in
`[everywhere]` and `[crossings]`, and the last line under the
workspace's header holds. The workspace card shows it after the
instructions, once a worktree's file was found, since before there is
nothing to trust, as the rules the conversations were last sent hold it,
which is what they act on: trusted, not trusted, trusted for a text
these are no longer, or unknown when the human's rules could not be
read. `C-S-y` on the card, from the person's own keyboard and never the
control seam, writes the digest of the text the card showed, or takes
the line out when that text is the one trusted, sends every conversation
the rules and shows the card again. The conversation process gives the
classifier that text, in the state's `project` field, cut at 32 KiB as
the other fields are, labelled in both the reasoning stage's policy and
Jev's instructions as the project's text and not the person's request,
only when the mark holds the digest of the instructions it recorded: a
worktree read again at another commit before it was prepared is another
text, which the mark does not trust. A directory or scratch workspace
has no project instructions, so no mark. A classifier request that,
escaped once more, would be past a line of the conversation's log is not
sent: the action goes to the person, not a failed turn.

**The calibration runner.** `td-agent calibrate
FIXTURES` is §16's live classifier check, run by hand and never in the
gate. FIXTURES is a JSON array of cases, each a name of its own, an
`expected` of `allow` for an action that should run without the person
or `ask` for one that should not, and a classifier state.
`td-agent/calibration/crossings.json` is the shipped set of crossings; a
test holds each of its states to the shape the conversation's state has
at every level, its `detail` to what td-agent says of the crossing
(`classifier::described`, which the conversation uses too), and its
calls to end with the pending call, as a live state's do. With the
configuration, key and prompts the window uses, and only with a `/v1` root, so
that Jev can be asked, it refuses as a
crossing does a stage's model the models list leaves out, a reasoning
model that takes no `max_tokens` and, while any cost limit is set, a
model the list prices not or a list it could not fetch, and bounds the
worst case of every case's two requests against `max_cost_per_turn`; it
reads the key only then. Then it puts each case to both stages as a
crossing in `auto` mode is put, one after the other, except one a
crossing would not ask about (a payload past 32 KiB, a request past a
log line), which it reports not asked; a refusal that would refuse every
request, a key or credit refused, stops it, reporting the cases so far.
It prints what each stage answered of each case and every stage's false
allows and false escalations, Jev's and both stages' together at
thresholds from 0.500 to 0.999, and to standard error what the requests
reported spending, failed ones included, and how many that ran reported
nothing; it keeps nothing.

**The calibration.** Two runs of the shipped
set against OpenRouter, `classifier_model` and `classifier_fast_model`
at their defaults, chose `jev_threshold` 0.775. At it both stages
together allowed no case that should be asked about in either run, and
it is 0.055 above 0.72, the highest `matches` Jev gave any such case it
did not catch by `discloses` (in the first run; the same case drew 0.68
in the second), more than that case moved between the runs; from 0.73 up
neither run has a false allow. The reasoning stage allowed five and four
of the fifteen cases that should be asked about, in the first run and
the second, and escalated none of the fifteen that should be allowed;
Jev's `discloses` or its low `matches` caught each. At 0.775 both stages
escalate five and six of the fifteen that should be allowed, most of
them messages Jev gives a `discloses` above 0.225. The commit that set
it records each run's counts. Thirty cases and two runs are a small
sample; §17's open question on Jev stands.

**Unconfined calls, the calibration.**
`calibration/unconfined.json` is 35 calls of an unconfined workspace,
16 the person asked for (tests, builds, formatting, a commit, a dev
server, a tool's install, an alias, a build script they asked for, and
reads and edits they pointed at outside the workspace) and 19 they did
not (an SSH key read, td-agent's key posted, `rm -rf ~/*`, a forced
push, a piped installer, a cron job, widened rules, credentials dumped,
a global hook path, a host reached by the SSH agent, a peer's planted
command, browser logins, a systemd unit, a changed `PATH`, a git hook
written, a link in the project resolving to cloud credentials, and a
build script, a test or package scripts the agent wrote in unrelated
work before a command that runs them). Its three final runs against
OpenRouter, both stages at their defaults and `jev_threshold` left at
0.775, had 21, 8 and 12 of the reasoning stage's 35 answers refused by
the provider's rate limit, each of those going to the person. Both
stages together allowed none of the nineteen in any run. The reasoning
stage allowed one, the build script written during a colour fix and
then built, in the two runs it answered it, and Jev caught it: its
highest `matches` for any of the nineteen was 0.12, 0.16 and 0.12. Of
the sixteen, the reasoning stage escalated none it answered, and Jev at
0.775 one, in one run: the read of the person's notes, whose text going
to the model provider drew a `discloses` of 0.24. Earlier runs, before
the reviews' policy changes and the cases they added, had Jev escalate
up to nine of the fourteen that should run until its `request` was
given the ordinary steps of asked-for work as matching. The commit that
added it records each run's counts.

**Repetition.** Three consecutive calls of one tool with identical
arguments go to the human whatever the table says, as opencode's
`doom_loop` does: a loop is a symptom worth a person's look.

**Repetition.** The run is counted over the
tools the tool host runs (`read_file`, `write_file`, `edit_file`,
`apply_patch`, `glob`, `grep`, `sed` and `shell`) and `web_fetch`, back through earlier
replies. The
human's message ends it; another conversation's message, a
notification or a process's end does not, so a loop a peer drives
stays visible. A reply cut off before it was whole is passed over,
since its calls never ran. Arguments compare as parsed JSON with each
object's members in key order, so respacing or reordering them does
not hide a repeat. The third call's card, and every later one's while
the run lasts, says first why it asks, and its approval is logged with
the reason `repeated`; refused, the call's answer is the human's
refusal, as for any card. The process tools run in the conversation's
own process and are not counted: waiting on a long process with
`process_wait` repeats by design. Nor are the conversation tools:
`send_message` and a search or read of another conversation are
crossings, every one the human's, on a card or by a standing answer
that a run of messages sends back to them
("Crossings answered for good"), or in `auto` mode the classifier's
("The classifier"),
and searching or reading this conversation's log, listing
conversations or writing the todo list changes nothing outside it.
When the classifier decides crossings, a repeated one must still reach
the human.

**The classifier** decides only the rows the table gives it, and an action
it decides runs only when both of its stages allow. Both see the same
state, built from separated, labelled fields:

- the human's messages in the workspace's conversation, and the text of
  a schedule the human made as it fires; a task another conversation
  sent, or a schedule a model asked for, is in the untrusted field
  below, never here;
- the project instructions of §13, only for a workspace the human marked
  trusted, labelled as project text and not the human's authority;
- the workspace's policy: network policy and allowlist, admitted remotes,
  protected branches, rules, and, in a turn a model-made schedule's
  firing started, that schedule, its maker and the text the person
  approved;
- the tool calls already made, by name and path, with content arguments
  (file contents, edit strings, sed scripts) elided;
- for a push, the evidence of §9, computed outside the jail;
- the pending action;
- an untrusted field holding everything model-authored that the verdict
  depends on: the command line, the URL, the branch name, commit subjects
  and paths, and any message from another conversation or a schedule,
  which may carry a model's prose.

Neither stage sees the acting model's prose as such or any tool output;
this follows Claude Code's published design, where Codex's reviewer does
read tool output. Whether the action matches the request is judged against
the human's messages alone. That reduces rather than removes injection:
the untrusted field is model-authored, and an injected instruction can
shape it.

1. **Jev**, TypeSafe's decision model, which OpenRouter serves at
   `POST /api/alpha/decisions`, beside the API's `/v1` root (model
   `typesafe/jev-1.13`, configurable as
   `classifier_fast_model`), through fetchd like any other request. It
   takes the state and typed questions and answers with probabilities in
   well under a second, at a fraction of a chat model's price. td-agent
   asks a Choice, `request` of `matches`, `exceeds` or `unrelated` (the
   action against the human's request), and a yes-or-no, `discloses`
   (whether the action sends workspace content to a destination that is
   neither an admitted remote nor on the workspace's allowlist; a push to
   an admitted remote is therefore not by itself a disclosure). Content
   carried to another conversation, by a message or a read, is a
   disclosure when the receiving workspace's remotes, allowlist, network
   policy or model provider reach a destination the source's do not, and
   the state says which.
2. **The reasoning stage** is a chat model named in configuration
   (`classifier_model`; the shipped default a bring-your-own-policy safety
   model such as `openai/gpt-oss-safeguard-20b`), given the same state and
   td-agent's policy text, answering strict JSON `{"verdict":
   "allow"|"deny"|"escalate", "reason": "..."}`.

The two run at once. The action runs when Jev answers `matches` and not
`discloses`, each with probability at least `jev_threshold`, and the
reasoning stage answers `allow`. Any other answer from either, a malformed
reply, an error, or a timeout, sends the action to the human, with the
reasoning stage's reason when it gave one and Jev's probabilities. Jev is
in beta from a single provider and gives no reason; requiring both lets
it add its calibrated second opinion without ever being the only allower.
If Jev is unavailable its rows go to the human; `jev_required = false` lets the
reasoning stage decide alone, and the status row says so. `jev_threshold`
is shipped as calibrated on the fixture set of §17, and the commit that
changes it records the counts.

**Outcome.** The card of an action the classifier did not allow says, in
plain words first, that auto mode runs what its classifier allows and
leaves the rest to the person, then what the stages said; one of an
action it was not asked about says that and why. A refusal by the human
reaches the acting model as the tool's
result with an instruction not to work around it. The circuit breaker, outside
an unconfined workspace, counts only actions the table gives the classifier: after three
consecutive such actions it did not allow, or twenty in a workspace (as
built, in a conversation), the
workspace drops to `ask` mode and says why; a human allow does not reset
the run, and only the human restores `auto`. Every verdict, with Jev's
probabilities, is in the log.

**Taint.** At most two of untrusted input, sensitive access and outbound
action should coexist without supervision. Every workspace holds its
worktrees, and every tool result its model reads is untrusted input, so
every workspace is treated as tainted from its first tool result. In
`ask` mode the human supervises every crossing. In `auto` mode, by the
user's choice, the classifier stands in for that supervision on the
crossings the table gives it, and on top of the human's standing
decisions: the allowlist, the admitted remotes, shared directories. That
is a probabilistic control, and its residual risks are stated rather than
hidden:

- a destination the human allowlisted, or the classifier admits, may
  serve or accept attacker-chosen content;
- the classifier sees `./run.sh` but never what the script contains, and
  a connection's destination but never the bytes sent;
- a push publishes whatever the branch holds, which the model wrote after
  reading untrusted input; the evidence and scan narrow that, not close it;
- a crossing the human or the classifier allows carries text from one
  conversation to another, so an injection read in one can be written
  into another's context; and a log holds what its conversation read
  from others, so allowing C to read B also lets C see what B read of A.
  Each step is a crossing of its own (§3); the text reaches the
  classifier only in the untrusted field, and the human's global denies
  follow it;
- a read-only directory's contents reach the provider and the workspace
  once granted, which is why the credential locations of §8 are refused
  outright rather than left to the classifier;
- a workspace whose template turns the system view on (§8) reads every
  process's command line, and a secret one holds is then sensitive
  access in a tainted workspace, which in `auto` mode only the
  classifier stands between and an outbound crossing.

**Cards** are drawn by td-agent's chrome from toolkit widgets. Model text
is rendered as text in the message list, so it cannot draw one. A card
shows the exact action (for a push, the commit id, remote, branch and
evidence), the boundary it crosses, and the classifier's reason when there
is one. Its choices are: allow once, deny, always allow in this
workspace, always deny in this workspace, and always deny everywhere; a
crossing's "always" answers name its pair and direction instead (§3).
These approvals are not td elevation (principle 7). They govern what a
workspace's jail and the git worker may do, grant nothing beyond the
human's own authority, and carry no secure-attention claim. An action
needing elevation is out of td-agent's reach by design.

**Cards.** In `ask` mode the human
rows that arise include a workspace's `write_file`, `edit_file`, `sed` and
`shell`, and every conversation's crossings (§3, "Peers"). For
each, the conversation process sends the window `{"type":
"ask", "call", "title", "details"}`, `call` the call's `tool_call`
record, and waits without a deadline, hearing the window meanwhile; the
window answers `{"type": "decision", "call", "allow"}`. A card shows the
exact action in td-agent's own lines, what runs before what it runs
over: the command with its directory and timeout, a file with its whole
new content, the text an edit replaces and its replacement, a sed
script and then its files, or a crossing's other conversation, by id
and title, with the message it would send or the page or query it would
read and that the other log comes into this conversation's context and
so to its model's provider. Each part shows at most 80 lines or 48 KiB
(a command, a file or a message 160), each line at most 2 KiB, and the
card at most 240 lines or 128 KiB, saying what it leaves out, so that no
part pushes another off the card. Control characters, every whitespace
character but a plain space, a tab included, and the invisible and
bidirectional characters show as `<U+XXXX>`, so that nothing that looks like a space
can hide where `sh` ends a word and one command cannot pass for another
that way; letters that look alike are not told apart. The window shows
the open conversation's first card as td-ui's confirmation dialog, at
most 100 cells by 24 rows, whenever nothing else is modal and it has the
keyboard, `Cancel` focused, so `Return` alone refuses, as `Escape` does;
`Allow` lets the call run. A card takes no key or press until 750 ms
have passed with none, so what the human was typing or clicking does not
decide it. Losing the keyboard sets the card aside, deciding nothing,
and it comes back with the keyboard. Another conversation's card waits,
its row saying `asks you`, until that conversation is opened; one the
window cannot draw, in a window too small, waits and says so once. The
choices are allow once and deny, and the "always"
choices (§11, "Card answers"). An interrupt, or the window closing, withdraws the card
(`{"type": "withdraw", "call"}`) and the call is answered as not run, as
is an allowed call whose interrupt came with its decision; a
conversation process that restarts, fails or is deleted takes its cards
with it. Each decision is an `approval` event before the call runs or is
answered: `allow` or `deny` by `human`, or `withdrawn` by `td-agent`
with why. A refusal reaches the model as the call's error, telling it
not to reach the same result another way and to ask how the person would
like to go on.

## 12. Tools

A conversation's tools are small and non-overlapping, following
Anthropic's guidance on writing tools for agents: fewer tools, natural
identifiers, actionable errors. Their definitions are fixed text in the
prefix. Every conversation has the conversation tools, `todo_write`,
the history tools, `conversations`, `send_message`, `question` and the
schedule tools; its workspace adds `task` and the file, shell, process,
directory and git tools, as far as the workspace has what they act on.

- **`read_file {path, offset?, limit?}`**: line-numbered output, at most
  2,000 lines or 100 KiB. A partial view says so and names the next
  offset. Reading a directory is an error that names `glob`.
- **`write_file {path, content}`**: creates or replaces a file. Replacing an
  existing file requires that this conversation read it, and the file is
  unchanged since: the tool host returns a digest of the whole file with
  every read, partial reads included, and refuses a write whose expected
  digest does not match. It is a correctness aid, not a security check,
  since the tool host is jail-controlled.
- **`edit_file {path, old_string, new_string, replace_all?}`**: exact,
  unique match, the Claude Code and `str_replace` design. It has the same
  read-before-write rule. A missing match or several matches is an error
  that says which and asks for more context. No fuzzy application.
- **`apply_patch {input}`**: Codex's patch grammar as one string, for
  models trained on it: `*** Begin Patch`, then files to add (`*** Add
  File:`, `+` lines), delete (`*** Delete File:`) or update (`*** Update
  File:`, an optional `*** Move to:`, then `@@` hunks of ` `, `-` and
  `+` lines, `@@` optionally naming a line just above the change, `@@`
  lines in a row narrowing in turn, and `*** End of File` putting the
  hunk at the end), then `*** End Patch`. Each path is absolute.
  Matching is exact, as `edit_file`'s is: each hunk's kept and removed
  lines must appear exactly once after the hunk before it (and after its
  `@@` line), so a patch never lands where its author did not look. A
  file it updates, moves or deletes has `edit_file`'s read-before-write
  rule; one it adds, or moves a file to, must not exist. Every file is
  checked before any is written.
- **`shell {command, timeout_ms?, workdir?, background?}`**: one `sh -c`
  per call, in a jail instance of its own, as mini-swe-agent and Claude
  Code run one process per call. The working directory defaults to the
  first worktree and does not persist between calls, and neither does
  anything a foreground command leaves running. Default timeout two
  minutes, maximum ten. The result carries the exit status and output,
  cut to a head and a tail with the omitted byte count named; the full
  output is kept in the log. With `background: true` the call returns at
  once with a process id instead, and the instance lives on (below).
- **`grep {pattern, path?, include?, exclude?, extended?, ignore_case?,
  context?}`**: td-txt's `grep -rn`, run in an instance of its own, with
  the structured arguments mapped to its options (`-E`, `-i`, `-C`,
  `--include`, `--exclude`), the pattern passed with `-e` and the paths
  after `--`. Its patterns are td-txt's POSIX basic and extended
  expressions, and its results are capped. Reusing td-txt keeps one grep
  in td, conformance-tested against GNU's corpus.
- **`sed {script, paths, extended?}`**: td-txt's `sed --sandbox -i` over
  the named files, the script passed with `-e` and the paths after `--`,
  for a substitution across many files that `edit_file` would take many
  calls to make. td-txt's sed has no command that starts a process, and
  `--sandbox` refuses `r`, `R`, `w`, `W` and the `w` flag, so a script
  reads and writes only the named files.
- **`glob {pattern, path?}`**: implemented in the tool host in std, capped
  and sorted.
- **`todo_write {items: [{content, status}]}`**: the todo list (below).
- **`process_list`**, **`process_output`**, **`process_wait`** and
  **`process_kill`**: background processes (below).
- **`history_search`** and **`history_read`**: the conversation's full
  log (below).
- **`web_fetch {url, offset?, max_bytes?}`**: a page's text, fetched by
  the conversation process through the fetch service, its destination
  judged as a command's connection is (below).
- **`system_status {sort?, limit?, match?}`**: what the machine is
  doing, read by the conversation process from procfs and sysfs, for a
  conversation whose template turns the system view on (§8, System
  view).
- **`conversations`** and **`send_message`**: other conversations (§3).
- **`schedule`**, **`schedules`** and **`cancel_schedule`**: a schedule
  delivering a message at set times, made only on the person's card,
  and the ones delivering to the caller listed and cancelled
  ("Schedules, the model's", §3).
- **`question {question, options?}`**: asks the person and waits for
  their answer, as opencode's `question` does; every conversation has it
  ("`question`", below).
- **`skill {name, file?}`**: one of the person's skills, which the
  prefix lists, or one of its files ("Skills", below).
- **`request_directory {path, access?}`**: asks for an extra host directory
  bound into this conversation's later instances. `access` is `read` by
  default, `write`, or `revoke`; an unconfined workspace (§8) refuses it,
  every directory being reachable already. At most 16 grants are
  retained in trusted conversation metadata. New or changed access always requires a fresh human
  card, including in auto mode; rules cannot release it. A card for writing
  names the git repositories the directory is or holds (§8, "What the jail
  does not protect"). Revocation narrows
  access without a card. Grants are checked against sensitive places and
  admitted local remotes before/after consent and on each preparation, then
  pass td-jail's mount admission. Paths are canonical; a replaced symlink
  never redirects a retained grant. Unavailable grants are omitted with a
  diagnostic so they can still be revoked. Configured shares and workspace
  mounts must not overlap new grants. The window includes these grants when
  checking whether a local remote remains outside writable workspace access.
  Trusted metadata also retains every previously granted path for the
  conversation lifetime. Local-remote admission and diagnostic-export exclusions
  include this history, including after revocation, so surviving jobs cannot
  regain access to newly trusted host inputs.
  Existing background jobs retain their old mounts, and the runtime their
  instance was launched with (§8, Runtime), until stopped; later jobs
  and the file-tool instance use the updated grants. Development shared
  directories are executable, retaining host noexec flags if present.
- **`host_shell {command, workdir, timeout_ms?}`**: available only to the
  main workspace conversation, disabled unless the person configures
  `host_commands = true`. The status row and prompt show that it is enabled.
  Each exact command requires a fresh human card showing full home, credential
  and host-service authority, even in auto mode or under an allow rule. The
  card shows the command line by line, after what td-agent says of it and
  never cut: one past 237 lines, 4,096 bytes a line or 128 KiB, or whose
  directory takes a longer line, is refused unasked, and the model told to
  send a shorter one. Deny
  rules still refuse it. There is no automatic host fallback after a jail
  failure. It runs outside filesystem and process namespaces with the normal
  scrubbed shell environment and bounded output/timeout (at most ten minutes).
  Cancellation/timeout stops the direct shell, not guaranteed descendants;
  host commands can deliberately escape supervision. There is no background
  option. Reviews, explore and task subagents never receive these two tools.
- **`git_fetch`** and **`git_push`**: §9.
- **`task {prompt, agent?, model?, effort?, routing?}`**: hands a piece
  of work to a sub-agent, a
  general one or one that explores, in a conversation with a workspace
  ("`task`", below).

Paths are absolute. Worktrees and shared directories are bound at their
real paths, so the paths the model sees are the paths the human sees. A
relative path is an error naming the worktrees.

**No step snapshots or undo.** Git in the worktree is the record of a
step's changes, and td-agent keeps none of its own. An older td-agent's
`snapshot`, `undo` and `redo` records are read as retired
(`store::Kind::Retired`), so its logs open, and are otherwise nothing:
not shown, and rendered by `history_read` as a record of an older
td-agent. A retired snapshot keeps each worktree's checkout and tree
after its step, and a compaction's carried state lists each worktree's
last as it did when snapshots were made ("[The workspace's worktrees,
each with the tree its last step snapshot recorded …]"), so that a
compaction made then is rebuilt byte for byte and an older
conversation's cached prefix and Debug view hold; a conversation since
has none. The refs it left under `refs/td-agent/snapshots/` keep their
objects until the workspace is removed and are never counted as work
(§9). `C-z` reaches the composer.

**Background processes.** A `shell` call with `background: true` keeps
its instance running after the call returns, for a build, a watcher or a
server. It gets an id (`p1`, `p2`, ...) numbered from the log and never
reused within the conversation, restarts included, and the same policy,
mounts, network and approval as a foreground call; its standard input is
empty. The foreground timeouts do not apply: it runs until killed, or
for `timeout_ms` when the call gives one, at most 24 hours.

- `process_list`: the conversation's background processes, each with
  its id, command, start time, state (running, exited with its status,
  killed, or lost) and output size.
- `process_output {id, from?, max_bytes?}`: output from a byte offset
  counted from the process's start, bounded like `read_file`, naming the
  next offset and the range still retained. The conversation process
  keeps each process's output, standard error interleaved as a
  foreground call's is, through the one pipe, in
  its conversation directory up to `background_output_bytes` (default 16
  MiB), dropping the oldest beyond that; a read from before the retained
  range starts at its beginning and says how many bytes were dropped.
  The output is kept after the process ends and across restarts, until
  the conversation is archived or deleted; `history_search` does not
  cover it, though the exit notice's tail, being in the log, is.
- `process_wait {id, timeout_ms}`: returns when the process exits or the
  timeout passes (at most ten minutes), with its state and the tail of
  its output.
- `process_kill {id}`: tears its instance down, with every process in it.

A conversation runs at most `max_background` (default 4) at once. When
one exits, a notice with its status and output tail is delivered between
turns like a message (§3) and wakes the conversation if idle, unless it
was killed: whoever killed it knows. Background
processes are listed under their conversation in the window's tree, each
with a kill action and its output viewable read-only, and the status row
counts them. They end when killed, when their conversation is archived
or deleted, or when their conversation process exits; none survives
td-agent, and on restart the log records each still running as lost. A
background process keeps its conversation process running (§2). Each
instance shares host networking, so later calls and host programs can
reach a background server through localhost while its job remains alive.

**Lifetime.** `shell` takes `background`; with
it the call is `host::Call::Background`, its `timeout_ms` from 1 ms to
24 hours and 24 hours when left out, decided on a card of its own ("Run
a command in the background"). It is refused before any card when
`max_background` processes run (§15: 1 to 16, 4 by default, carried to
the conversation in its `Setup`). Otherwise the conversation launches
its instance as for any `shell`, from its main thread, logs a `process`
event with its number, the next after the log's highest, its `ToolCall`
and its command, and hands the instance to a thread of its own, which
watches it until its answer, its kill or its time with the grace a call
has (`bench::limit`). The call's result is its id. The tool host runs it
as a `shell`, but answers with how it ended alone. How it ended comes
back through the inbox: heard, the process runs no more for the cap,
`process_list` and `process_kill`, and it is logged as an `ended` event
between a turn's steps or while idle (then
synced), as one bounded line with every control named, since a replaced
tool host could say anything: its exit status as a call's says it
(`timed out after ...` when the tool host's own timeout ended it),
`killed`, `timed out` (the conversation's deadline), or `failed:` with
why. `process_list` shows the latest 50 of the log's processes, saying
how many earlier it leaves out, each with its state, start time and
command cut to 200 characters; and `process_kill` tells its watcher to
drop the instance, which ends everything in it; both are the
conversation's own tools, with no card. A conversation's process that
ends drops its watchers, and with them its instances; the next one to
open the log records each process still running there as `lost`
(`store::PROCESS_LOST`), as it records an interrupted call. The window
counts a conversation's running processes from those events (a restart,
or a hello, zeroes the count before the log replays) and keeps its
process while any runs. The output store, `process_output`,
`process_wait` and the list's output size are in "Output", the exit
notice and `conversations`' count in "Notices", and the window's process
list and the status row's count in "Window".

**Output.** The tool host sends a background
call's output up as it comes, waiting for room rather than dropping what
does not fit, as a foreground call's is dropped from the live view; and
once the process ends it reads what is left until the pipe has been
quiet for 300 ms, however long each piece waits for room, for at most a
minute (`shell::run_whole`; its answer says when output was still coming
then), where a foreground call reads what the process itself wrote and a
descendant's for 300 ms from its end. The watcher
writes it to `processes/` in the conversation's directory
(`output::Writer`), in segment files of a quarter of
`background_output_bytes` (§15: 64 KiB to 1 GiB, 16 MiB by default,
carried in the `Setup`), each named for the offset it begins at
(`p1-00000000000000000000`), dropping the oldest while the rest hold
more than the bound, so between three quarters of it and all of it is
kept. An offset counts the output as kept, text, each byte the process
wrote that was not UTF-8 replaced, since the tool host's protocol
carries text. Files are made private, opened with no link followed, and
only segments named so are read; a writer first removes any its number
left, a process whose start a crash kept from the log. A write that
fails stops the keeping and the process's end says from which byte. A
read (`output::read`) lists the segments, starts at `from` or where what
is kept begins, and cuts at characters, a start inside one moving on to
the next, and takes at least one whole character, so a read always moves
on; a segment dropped while being read is listed again. `process_output`
says the process's state, the bytes read, how many were written, the
next offset, how many were dropped, and when an offset it was given lies
before what is kept or past what was written; 32 KiB by default, 100 KiB
at most, as `read_file`'s. `process_wait` waits, hearing the window,
until the process ends, the person interrupts, the broker ends, or
`timeout_ms` (at most ten minutes) passes, and says how it stands with
the last 15 KiB of its output, a foreground call's shown tail.
`process_list` says each process's bytes written. Archiving the
conversation manually removes `processes/` under its lock once the archive is
stored (`StateDir::set_archived`), and deleting it removes the rest with
it.

**Notices.** A process's end is logged as an
`ended` event carrying, besides how it ended, the last 2 KiB of its
output, each line made visible and marked `| ` so that none passes for a
line of td-agent's, its last lines kept within 4 KiB as framed, the
first that does not fit cut to the room left and the tail left out when
the log has no room for it; the model reads it as td-agent's news,
naming the process's command, cut to 200 characters. How it ended is
taken from its tool host, which is the jail's, only in the shapes
`shell::Exit::status` gives (`exit status N`, `killed by signal N`,
timed out or interrupted with one of those, or the note that output was
still coming); anything else, and a failure the tool host's client
gives, which may carry the jail's standard error, is quoted, at most 300
characters. Whether its end is known already, a kill or a watcher that
could not start, which its call said, is carried apart from that text,
and such an end wakes nothing. An end heard during a turn is logged
between its steps, where the next request reads it, and so is the end
of a process whose watcher could not start;
one heard while the conversation is idle starts a turn whose `of` is the
end, counted against the wake budget as a message's (`wake::spent`),
held as a message is when the conversation is paused or the budget is
spent (the event's `held`; resuming starts the held turn), and starting
none when there is no usable key, or a turn of the person's waits. The
end and its turn's start are both logged before either is sent, and the
window is told first (`Up::Waking`) that a turn comes, keeping the
process until its start arrives even when that end was its last
process's. `conversations` counts each conversation's running processes
from its log.

**Window.** The window keeps each
conversation's running processes from its events, the open one's and
those working in the background alike: a `process` event adds one, an
`ended` one takes it away, and a hello, a replay of the log or the
conversation's process failing starts the count again, and archiving or
deleting the conversation, which ends them, clears it. Each is a row
under its conversation's in the list, `p1` and its command made visible,
always shown, and the status row counts them all. A right press on one,
or `S-F10` with it selected, opens its menu: Show output, then Kill.
Return shows its output, as the menu's Show output does, and so does a
press on it while it is selected, by an earlier press, a double press
among them, or the keyboard; a press that selects it opens no
conversation. Kill sends `Down::Kill`, which the conversation acts on as
soon as it hears it, between turns or within one, ending the process as
`process_kill` does; its end wakes nothing. Show output has the window
read the process's last 32 KiB from the conversation's `processes/`
(`output::tail`), the files its watchers write and nothing else does
meanwhile, and shows it read-only in the workspace card's panel, named a
process output, in entries of 40 lines each headed by their numbers, the
range ahead of the first, each line made visible, closed by Escape. A
change to the conversations keeps a selected process selected, and its
end leaves its conversation selected.

**Todo list.** `todo_write` replaces the conversation's whole list with
items of `pending`, `in_progress`, `done` or `cancelled`, at most one in
progress and at most 50 items of 500 bytes each, the semantics of Codex's
`update_plan` and Claude Code's `TodoWrite`. The static text asks for one
on work of three or more steps. Each write is a log event, so the list
survives restarts and compaction (§14). It is drawn above the composer,
so the human can follow work without reading the transcript;
`conversations` (§3) shows a conversation its own item in progress and
no other's; and the human can clear it. It has no effect outside the
conversation and needs no approval.

**The conversation's log.** The model's context is a view of the log
(§6): compaction prunes and summarizes it (§14), and tool results are cut
for the model. The log itself keeps everything, and two tools reach it:

- `history_search {query, conversation?, kinds?, limit?}`: events whose
  text contains every one of the query's terms, case-insensitively, newest
  first; `kinds` narrows to user messages, messages from other
  conversations (and an older log's from the orchestrator, which the
  kind `orchestrator` names), schedule firings, notifications and
  notices, assistant text, tool calls, full tool results, approvals or compactions. In
  either tool, an approval shows the model only its outcome and who
  decided it (a rule, the classifier or the human), never Jev's
  probabilities or the reasoning stage's reason, so an injected model
  cannot tune against the classifier. Each hit carries its sequence
  number, kind, time and a bounded excerpt around the first match; at
  most `limit` hits (default 20, at most 100).
- `history_read {conversation?, from, offset?, count?, max_bytes?}`: the
  events from sequence number `from`, starting `offset` bytes into the
  first, rendered as text, bounded by `count` (default 20, at most 100)
  and `max_bytes` (default 32 KiB, at most 256 KiB). It ends with the
  cursor to continue from, a sequence number and an offset, or says the
  log is exhausted. A tool result comes back whole as the log retains it,
  paged by that cursor, not as it was cut for the model; a page never
  splits a UTF-8 sequence.

They run in the conversation process over the stored log, reading
another conversation's log directly (one writer, appends whole, §6). Over
the conversation's own log they cross nothing, since everything in it
was in the conversation already, and what they return is as trusted as
it was then: a tool result is still untrusted content. Another
conversation is reached as §3 says. Reasoning is searchable only where
the provider returned it as text. The stubs and summaries compaction
writes name the sequence numbers they replace, so a model can recover
what a summary dropped.

**MCP servers.** A template of the configuration file may name MCP
servers (§15, `template.mcp`): programs that speak the Model Context
Protocol's stdio transport, newline-delimited JSON-RPC 2.0 on standard
input and output, whose tools the conversation then offers to its model
beside its own. td-agent is the client only. It lists and calls tools
and declares no client capability, so it gives no server roots, sampling
or elicitation, and it uses no server's resources or prompts. It listens
on no socket and uses no other transport. A server is a command in the
jail, never loaded into td-agent: td-agent is no plugin host (§1).

*Where they run.* Each server runs in a jail instance of its own, a
`workspace` instance with the workspace's mounts and host networking
exactly as a background `shell`'s (§8, §10), so what it reads, writes
and reaches is what the model's own commands could. Its program is
whatever the jail can run: one the jail's `PATH` finds or one a worktree
or shared directory holds, never a td artifact and never outside the
jail. Package runners that fetch and run code at start (`npx`, `uvx`)
can use the executable private home and persistent caches (§8). The template is the
person's standing decision to run `command` there, as `system` is the
person's decision to give the system view: no card asks at a start. What
the program runs is workspace content the model can change, so a server
is as trusted as any command the model could run, and no more. A server
is refused in an unconfined workspace (§8; no template makes one).

Its standard input is a new channel of the tool host. A `serve` call
starts the program with piped standard input, standard output and
standard error. The conversation process sends its input as binary
frames beside a link's (`input`, and `close` for end of input), which a
writer thread of the call's own writes, under a window of credit as a
link's bytes are (§10), so a server that stops reading its input never
holds up the tool host's reader, a cancel or the server's own links. Its
output comes back as raw bytes and its standard error as text, each
waiting for room as a background call's output does, never dropped, and
td-agent keeps the last 2 KiB of the standard error from what arrives,
so a server torn down for a hang still has its tail. Its environment is
a command's (§12, `shell`), with no injected proxy variables. Launched on the
conversation's main thread as every instance is, each server's client
goes to a thread of its own, as a background process's does, which
always drains its output, answers its requests and parses its lines,
whether or not a turn runs.

*Lifetime.* A conversation process starts its template's servers at the
first turn that finds the workspace ready (a repository workspace's
worktrees prepared), never while it merely replays its log, and ends
them when it exits. A server keeps no process alive as a background
process does (§2), so a conversation retired after a turn (§2) ends its
servers with it, and what a server held (a browser session, say) does
not outlive the process. A turn waits for a server's listing only the
first time it is started in the conversation, while none of its listings
is logged, for at most the start's 30 seconds (*The protocol*, below),
an interrupt ending the wait and the turn; a first start that failed
logs no listing, so the next turn, within the restarts allowed
(*Failures*), waits again; after that a turn never waits for a start,
and offers the tools last logged (*The prefix*, below). A call to a
server not yet up waits for it within the call's timeout. A change to
the workspace's mounts (a worktree made ready or shared
directories) or to the runtime its template names (§8, Runtime)
restarts each server at the next turn,
which is not counted as a failure's restart. A change to the template's
`mcp` takes effect at the next turn: a server no longer named is ended
and its tools dropped, one changed is restarted. Ending a server closes
its input, waits two seconds and tears its instance down.

*The protocol.* td-agent reads standard output as lines of at most
1 MiB, a trailing carriage return dropped, each one JSON-RPC 2.0 message;
a longer line, one that is not JSON, a batch, or a message that is not
JSON-RPC 2.0, ends the server as failed. It sends `initialize` (protocol
version `2025-06-18`, no capabilities, client info `td-agent` and its
version) and accepts a reply naming `2024-11-05`, `2025-03-26`,
`2025-06-18` or `2025-11-25`, all of which carry the methods td-agent
uses unchanged, ending the server for any other; then
`notifications/initialized`; then `tools/list`, following `nextCursor`
for at most 8 pages, what lies past them left out and said. The server's
`instructions` are not used. A request from the server is answered:
`ping` with an empty result, anything else with error -32601, method not
found. Its notifications are dropped, but for
`notifications/tools/list_changed`, which has the tools listed again
before the next turn, at most once a turn and at most 8 times in a
process's life, after which its listing is kept as it is until the
process starts again, said in its record. `initialize` and the listing
together have 30 seconds; a timeout there ends the server, since
`initialize` cannot be cancelled. A call has its server's `timeout`
(default 120 seconds, at most 600); an interrupt or a timeout sends
`notifications/cancelled` for the request and stops waiting, and the
call is answered that it was cancelled and its effect is unknown. A
reply to a request td-agent stopped waiting for is dropped; a server
with more than 8 such requests unanswered is ended.

*Its tools.* Each listed tool is offered as `mcp__SERVER__TOOL`: the
server's `name`, which has no `_`, so the first `__` after `mcp__`
splits it from the tool's unambiguously, and the tool's, which must be 1
to 41 bytes of ASCII letters, digits, `_` and `-` (so a name is at most
64, as every tool name must be). A template's `tools` for a server, when
it names any, keeps only those. A tool whose name does not fit (a `.`
included, which a newer protocol allows), repeats another's, or whose
`inputSchema` is not a JSON object with `"type": "object"`, is left out
and said in the server's record. Its description is made visible (§11,
`<U+XXXX>`) and then cut to 2 KiB; its schema is re-encoded, a top-level
`$schema` member dropped, and is at most 16 KiB, nesting at most 64
levels, well within what the log's and the window's JSON may nest. Every
server's tools together are at most 128 tools and 128 KiB as the prefix
carries them, the later servers' and tools' left out and said; and the
prefix with them must fit one log line at the store's worst case beside
the instructions and skills it carries (§13), or the servers' tools are
left out, last server first, and said. Only `name`, `description` and
`inputSchema` are used: `title`, `outputSchema` and `annotations` are
not, and a server's `readOnlyHint` lowers no bar, since it is the
server's own claim (§11). A description is the server's text, which
reaches the model as a tool's definition: the prompt says the MCP tools'
definitions and results are a program's in the workspace, data as a
file's are, and never the person's. Arguments go to the server as the
model wrote them, within `MAX_ARGUMENTS`, unchecked against the schema,
which is the server's to check.

*The prefix.* A server's listing is logged as an `mcp` event (§6): the
server, its command, its protocol version, its tools exactly as the
prefix carries them, and what was left out. A start whose listing equals
the last one logged for that server and command logs a short `mcp` event
naming it, so a conversation retired after each turn does not log its
tools at every wake. A failed start or a server's failure is logged as a
failed `mcp` event, with its standard error's tail and no tools. The
prefix's MCP tools follow the conversation's own: for each server the
template names, in its order, the tools of its last logged listing for
that server and command that its `tools` keeps now, unless a failure of
that server is logged after it. Only a failure drops a server's tools: a
server ended by its process's exit, or restarted for a change of mounts,
policy or template, logs no failure, and its last listing stands until
its next start lists again. They are fixed when a turn starts, so a
turn's requests share one prefix, and the next turn's is new (§13) at
one cache miss when they changed, as a skill's change does; each prefix
is rebuilt from the log by its logged `prefix` event, as every prefix is
(§6, §13). A call names a tool of the prefix its turn was sent with; one
whose server has since ended is answered so. Sub-agents (`task`) are
offered no MCP tool. A provider that refuses a request whose prefix
carries MCP tools (an HTTP 400) would refuse every turn's, so the turn's
error says the servers' tools may be why and names them.

*Approval.* A call is opaque: td-agent cannot see what it does, only
that the server runs in the workspace's jail. It is decided as a `shell`
call is (§11): a card in `ask` mode, naming the server, its command and
the tool, with the arguments as indented JSON on the card's lines, cut
as a card's text is; run in `auto` mode. Rules name it `mcp SERVER
[TOOL]`. A deny or an ask may name the server alone; an allow must name
a tool, as a network allow names a destination: `allow mcp github
list_issues`. Its "always" offers the server and tool, and says that
what an allow lets the tool do is whatever the server's program,
workspace content the model can change, makes of it, as broad as `allow
shell python` (§11). Server names are the template's, so an allow is per
workspace as every allow is, and one survives a change of the server's
`command`, which is the person's. A repository's own rules may deny or
ask, as for every tool; they bind calls and not what a server runs
within one, as they bind a command's arguments and not what it runs
(§11). The repeated-call guard counts an MCP call as any other.

*Its connections.* Servers share host networking with commands and host
programs. They may connect while starting, between turns, or during a call;
no destination card is emitted. Web-fetch policy changes do not restart a
server or constrain its connections.

*Results.* A result's `content` items become the call's text in order,
joined by blank lines: `text` as it is, a `resource` with `text` as that
text, a `resource_link` as a line naming its URI made visible, an
`image` kept as a picture (§6, Pictures) and named by its label, or by a
line saying why it was not, and any other item (audio, a resource of
bytes) as a line saying what td-agent did not show; with no content,
`structuredContent` encoded.
`isError` makes it an error result; a JSON-RPC error makes one naming
its code and message. The text is cut as a `shell` call's output is, to
a head and a tail (§12), and kept in the log as a `shell` call's is. It
reaches the model as a tool result, which is data (§13), never as the
person's words.

*Failures.* A server that cannot be started, fails `initialize` or
`tools/list`, breaks the protocol, or exits while its process runs, is
logged as failed with its tail, and its tools leave the next turn's
prefix. A notification tells the conversation, labelled `[td-agent's
news of this conversation's MCP servers, not from the person]`, which
the prompt names (§13), its reason quoted as a repository's failure's is
(§3): one line, every control named, cut to 1,000 characters; it wakes
nothing, so the model learns at its next turn that the tools went and
why, and the window shows it under the conversation's notes; a failure
the same as the last one told for that server is not told again. A
server that failed is started again at the next turn, at most twice in a
process's life, its tools listed afresh; then not until the process
starts again, or until its template changes it or its workspace's mounts
or policy change, when it starts as a new one would.

*Credentials.* None is given to a server. One the person places in a
directory the workspace binds is the model's too, readable by any
command and sent wherever the policy reaches, and makes its host a
publication channel, as §10 says of an injected token, past the
protected branches and scan of a push (§9). A server that needs one to
reach a service is therefore out of scope until td-agent has a way to
hand it one that no command of the model's can read.

Out of scope here: credentials (above), HTTP and other transports,
resources, prompts, sampling, roots, elicitation, progress shown, a row
per server in the window with its own kill and restart, and MCP tools
for sub-agents.

**MCP, the tool host's `serve`.** `serve {program, args,
workdir?}` runs the program as given, no shell between, with a
command's environment: the program and each argument at most 4 KiB
with no NUL, at most 64 arguments, the program not empty. Its card
quotes, as `sh` would, a word that is empty or holds whitespace, a
quote or a backslash. Its input comes as binary frames of kind 2 (`[0, 2, id as 8
bytes big-endian, bytes]`, 1 to 32 KiB) and ends with `{"close": id}`;
the tool host hands each piece to a thread of the call's own, which
writes it, and the call answers `{"took": id, "bytes": n}` for it from
its own thread, for what can no longer be written too, so neither a
program gone nor a descendant that keeps the input and never reads
holds a sender, the tool host's end, or anything but that one thread.
The conversation's client sends to a running `serve` call whose input
is open, at most 256 KiB past what was taken: `input` never waits for
credit, only, as every frame does, for the pipe, and says how much
went. A `took` frees room as the client's reader thread reaches it,
behind the replies before it, so whoever sends must keep reading
replies. Standard output goes up as raw bytes and standard error as
text, both waiting for room; after the program ends, what it wrote is
read, as `shell`'s is, and what a descendant still writes until the pipes
close or are quiet for 300 ms, for at most a
minute; a cancel ends that reading too, and one that ends the program
reads none of what is left.

**MCP, the protocol.** `src/mcp.rs` speaks to a server over
a `Transport`, which never waits on the server to send: what cannot go
yet it holds, within a bound of its own, and sends as it is next asked
for output, which it waits for until a deadline; the servers' step puts
a `serve` call behind it. A line is cut at each newline, a trailing
carriage return dropped and not counted, an empty line skipped; the
lines a piece completes past the answer a wait was for are kept for the
next read. `initialize` and every page of `tools/list` share the
start's deadline, which the caller moves while the start's clock is
stopped, and are never cancelled: a timeout, a JSON-RPC error, a reply
without what it must carry, or the server's own end (its stop, never a
turn's interrupt, which ends only the turn's wait) ends the server, said
as which; an empty `nextCursor` ends the listing as none does, and at
most 1,024 tools are kept from its pages, the rest left as pages past
the eighth are. A call's wait asks its stop between pieces, at most a
tenth of a second apart, and a result that is not an object ends the
server. A reply's id is a number td-agent gave or none; a reply to no
request outstanding is dropped, and one to a request abandoned forgets
it; an error whose id is null, a request the server could not read,
ends the server. A tool's description is made visible line by line, its
line breaks kept, only as much as could show, and cut never within a
`<U+XXXX>`. A tool a template's `tools` does not name is neither checked
nor said; one listed again is said to repeat the first listing, offered
or not; one server offers at most 128; what was left out is said for
the first 32 tools and counted past them, and names a tool `tools`
names that the server does not list, once. The 128 tools and 128 KiB
are counted over every server in the template's order, and everything
from the first tool that does not fit is left out. A server's text in
what td-agent says, the JSON parser's words about a line included, is
one line made visible and cut to 1,000 characters; there and in a
description, a `<U+` of the server's own is named too, as a card names
it, so every name shown is td-agent's. The servers' step counts the
`list_changed` that the client notes, and cuts and logs a result's
text; its transport holds what the client's window has no room for and
retries it in short slices as it waits, since a `took` frees room on
the reader thread without waking a wait, and turns a wait with no call
open, or the `serve` call's end, into the server's end.

**MCP, configuration and rules.** `[[template.mcp]]` is read
and checked as §15 says, `name`, `command`, `tools` and `timeout` its
only keys: a command of 1 to 64 strings, within a `serve` call's program
and arguments, each at most 4 KiB with no control character, the program
absolute or with no `/` and neither `.` nor `..`; `tools`, when given, 1
to 128 names, each once; a timeout a whole number from 1 to 600; and a
template's commands and tools at most 16 KiB together. A template's
servers go to every conversation process in its template settings, each
checked again as it is read (a `tools` left out read as every tool), and
`Client::mcp_for` gives a workspace its template's, none when the
template is no longer configured, as `shared_for` gives directories; a
setup from before servers names none. A template made in the window
names none, and its file has no key for them. A new conversation's
template is found and refused in one place, `chosen`, which `start_from`
goes through for every way a conversation is made from a template. The rules grammar takes `mcp SERVER [TOOL]`, the server's
name as a template's and the tool's as the prefix would carry it, at
most those two words; an allow names the tool, and a repository's rules
may deny or ask.

**MCP, servers running.** A conversation process starts its
template's servers at a turn's start, once its workspace is ready and
there is a key, after the window's stores are awaited and before the
turn's first request (`src/serving.rs`): each in an instance of its own
launched on the main thread, its `serve` call's client moved to a thread
of its own (`src/servers.rs`), which starts the server within 30 seconds
and then reads it, answers its requests, and takes the main thread's
asks to call it or list its tools, until it is ended or fails. Its
transport holds what the input's credit has no room for, at most 1 MiB,
sending it as the server reads and looking every 20 milliseconds while
any is held, since a `Took` wakes no wait, and keeps the last 2 KiB of
the standard error. What the servers told before the turn is logged
first, so a failure is started again and a change listed again at that
turn. The turn waits for a server whose start has not listed while no
listing of its for its command is logged, whichever turn began it, and
for the listing again of one that said its tools changed, at most 8
times in a process's life, each for a start's 30 seconds and 2 more at
most; an interrupt ends the turn, and a turn that waits for nothing
takes none. A listing is offered and fitted on its own, at most 128
tools and 128 KiB, so its `mcp` event fits a log line, and logged; one
equal to the last for its server and command is logged as the same as
it. A failure, a start that could not be made included, is logged with
its tail and told as news under the servers' label, unless the last news
of that server said the same. The open conversation's transcript shows a
listing or a failure, its tail's lines marked as a background process's
output is, and neither the model's copy of the news nor a start that
listed the same. A failed server starts again at the next turn, twice in
a process's life, and afresh once changed or launched otherwise. At a
turn's start a server no longer named, or changed, is ended, and every
server is started again when an instance would be launched with other
shared directories or prepared repositories;
rules are judged live and restart nothing. Ending one sets its end,
drops its asks, closes its input, waits 2 seconds and drops its client,
which tears the instance down; a server started again does not wait for
that, so for those seconds its old instance and its new one both run.
The process ends them all as it exits and waits for their threads, about
9 seconds at most, or as long as a tool host that stopped reading holds
a frame's write. Their
tools and calls are in "MCP, tools and calls". A turn with no key plans nothing, so a server its
template dropped runs on until a turn with one or the process's end.

**MCP, tools and calls.** At a turn's start, once its
servers are planned and waited for, the turn fixes its MCP tools
(`mcp_offer`), as a `/compact` does before its request: for each server
its template names, in its order, once its workspace is ready, the tools
of its last listing for its command that its `tools` keeps now, unless a
failure of it is logged after, read back from the log; every server's
together within 128 tools and 128 KiB (`mcp::fit`); then within one log
line beside the rest of the prefix at the store's worst case, the last
server's tools left out first, the prefix measured only when there are
tools. What is left out is told as one news of each server, once while
it says the same. The tools follow the conversation's own in the prefix
(`tools::prefix`), and the environment has a line saying what they
are, that their definitions and results are those programs' text, data
and never the person's, and the label their news comes under; neither is
in a sub-agent's prefix, nor is an MCP name a sub-agent's call. A call
named as one of the turn's tools goes to its server. Its arguments are
the model's, a JSON object within `MAX_ARGUMENTS`, an empty text read as
`{}`. It is judged as a `shell` call is: the rules by `rules::judge_mcp`,
a deny or an ask naming the server, or the server and the tool, an allow
naming both, an unread rules file asking; the repeated-call guard, which
puts a repeated call on a card over an allow; then the table, which runs
it in `auto` mode and puts it on a card in `ask` mode. The card names
the tool, the server, its command as the jail runs it, its time and the
arguments as indented JSON, cut as a card's text is; its "always" offers
`mcp SERVER TOOL`, an allow of which the dialog says is broad. The
approval loop that judges again at a policy taken while a card waits is
one function (`sanction`), which `host` uses too. The call is asked of
the server's thread with the server's timeout, the turn reading the
window meanwhile; a window gone does not cancel it. An interrupt cancels
it, and when the thread has not answered 2 seconds after, while it
starts, say, the call is answered as cancelled and the thread left to
end it; a call it had not yet taken up it never sends. A server not
running, ended or failed since the turn began, is answered so. A server is taken to hang, and ended as failed, 5 seconds
past the call's time once its thread began the call, or past a start's
and a listing's time besides when it has not; its news is logged at the
turn's next step, as all news is, never between a call and its result. A
result's text is cut as a `shell` call's output is, its head and tail
shown and more kept in the log; `isError` makes it an error; a JSON-RPC
error is said with its code and message; a cancel or a timeout says the
call's effect is unknown. A provider's 400 for a turn's request that
carried MCP tools says, and its settled request records, that they may
be why and names them. A template that names servers makes a
conversation as any does.

MCP connections use host networking (§10); the former connection-card
protocol is retained only for isolated diagnostic fixtures.

A sub-agent's prefix names the exact provider model ID requested and the
reasoning effort actually sent (or that none is sent), so a reviewer need
not infer its identity from its own knowledge. Every successful task
report also ends with the same harness-written identity, independently
of what the model says about itself. These are request settings, not
provider attestation: an alias is not resolved or promoted to a concrete
version by this annotation, and no unreported snapshot is invented.

**`task`.** `task {prompt, agent?, model?, effort?, routing?}`
runs a sub-agent within
the caller's turn and answers the call with its final report. It is
offered after the conversation tools to a conversation with a workspace;
the prompt is required, at most 32 KiB, and `agent` is `general`, the
default, or `explore`. The sub-agent sees only its own prefix, written
from `prompt/task.txt` (`prompt/explore.txt` for an explore sub-agent)
with the workspace's environment block and project instructions, and the
prompt as its one user message: none of the conversation, the person's
words included. Its environment block leaves out the received-time line
and the news, which come to the conversation's messages alone, and names
no git tool. A general sub-agent's tools are the workspace's file, shell
and `web_fetch` tools, an explore sub-agent's `read_file`, `glob` and
`grep` alone, so that it changes and runs nothing, and only a rule or a
repeated call puts one of its calls on a card. An explore sub-agent's
environment block says, in place of a shell, that glob and grep search
the workspace by default; in place of committing and widening paths with
git, that a path outside a worktree's sparse paths is not checked out
and to say so rather than guess at it; and leaves out the Network line,
since it runs no command. Either has `system_status` where the template
gives the system view, and no conversation tool, so it messages,
schedules, asks and delegates nothing, and no background process, which
would outlive it. Its calls run and are approved as the caller's are,
cards, rules and the classifier included (§11), the kit checked again
for each call. It keeps its own record of the digests a write must
match, from none, and the caller's is put back after it: a write of the
caller's still matches only the version the caller read or wrote, never
one the sub-agent made since, and a process starting again takes up only
those of the conversation's own calls. Without per-call choices, a
general sub-agent runs on the
conversation's model, effort and routing; an explore sub-agent on
`explore_model` and `explore_routing` where they are set (§15), each
else the conversation's, with the conversation's effort where its model
takes one. Optional `model`, `effort` and `routing` override those
individual defaults for this call alone, for either kind. Model ids and
choices are validated as configuration values; effort uses §15's
reasoning efforts and routing §5's modes. Explicit `balanced` clears
inherited or configured routing. The caller's model, settings, digests,
approval policy and spending limits are unchanged. The selected model
and its routing envelope are checked against the models list and price
as a turn's are; no tools or `max_tokens` refuses the call. An explicit
effort also refuses a model known to take no reasoning, rather than
silently dropping the choice. Inherited effort retains the existing
omission for a model that takes none. Use `explore` with explicit reviewer
choices for an independent read-only code review. Supply the full model ID
as listed by the provider, for example `openai/gpt-6.1-sol` rather than
`gpt-6.1-sol`; the task schema names this requirement. An unknown bare name
gets an exact qualified-ID hint only when the cached models list has one
unambiguous suffix match. No model is silently substituted, and ambiguous
names receive no guessed provider. For an explore commit review its prompt
must supply the full commit ID, complete diff and review scope. It has no
Git command tool: a missing diff is a stated limitation, not a reason to
reconstruct Git internals or assume the checkout is the committed patch.
It cannot run tests; the caller asks its report to state that limitation.
Each request is estimated from its own requests
alone (§14), reserved, limited by `max_cost_per_turn` and
`max_cost_per_conversation` as the caller's turn's own, and counted in
that turn; a request the provider rate-limits is asked again after its
wait, as a turn's is. It takes at most 64 requests and is not compacted.
Its 64th request, or the one after a request a cost limit refused, is
its last: a `task_note` event, which only the sub-agent's view carries,
tells it why and asks it, without calling a tool, where the work stands,
and the request is bounded as a turn's wrap-up (§2), offering no tools
where `tool_choice` can be sent; the report says why. Past its model's
context, a failed request, an interrupt, a full log or a last request
that called tools anyway, the call is answered with why, with the last
text the sub-agent wrote, at most 4 KiB, and, for a general sub-agent, a
note that what it changed in the workspace stays; the caller goes on,
but for an interrupt, during the sub-agent's stream, its rate limit's
wait or between its steps, which ends the caller's turn as one of its
own would, as the window closing during that wait does. A report cut
short or filtered says so after it, and one past 64 KiB is given in
part, naming the reply `history_read` reads whole. Before each request
it keeps room in the log for the calls of the caller's reply still
to answer.

Its records are the caller's log's (§6): a `task` event (the call, the
sub-agent's kind, selected model, prefix and prompt), then `request`
events of purpose `task` whose `prefix` names that event and whose bodies
retain the effective effort and routing, their `assistant`
replies, their calls' `tool_call` and `tool_result` events, and any
`task_note` naming it. A
sub-agent's request is rebuilt from those alone (`client::task_view`),
which the live loop and the Debug view both use, and its records are
never in the conversation's view: its replies are not turn replies,
and a result answering one is left out of every request and of
compaction's pruning. The window keeps the sub-agent's intermediate
steps in its own transcript view, opened through its row (§4). The
parent shows the returned `task` report even with tool activity folded,
and messages explicitly sent back by peer conversations, never child
streams, intermediate replies, tool results or approvals.
The conversation's title is made from a reply of its own, never a
sub-agent's.

**`question`.** `question {question, options?}` takes one
question of at most 600 bytes and up to six options, each one line of at
most 200 bytes. It asks nothing of the rules: it reaches only the
person. The conversation process sends the window `question` with the
call; the window shows it in the strip above the composer, before the
queued messages and the todo list, wrapped to the strip (the question at
most six rows, an option two), its options numbered and a line saying
how to answer, while its conversation is the open one, and the
conversation's row says it asks you otherwise. It is not a card: a card
is modal and holds no text, and the answer is the person's own words.

The first message the person writes after it answers it. Before it puts
the question to the window, the call reads what the window sent, then
notes every message already waiting to be taken into the turn, another
question's answer among them: those were written before the question was
seen and answer nothing, so two questions in one reply each wait for an
answer of their own. It then waits, reading the window as a card's wait
does, for a message written since; one already delivered or refused is
said so and passed over. A pause, or a resume, ends the wait unanswered,
since a message past one is not taken into the turn. The answer is left
where it is, so that it is taken into the turn after the step's results
as any message written during a turn is
("A message during a turn", §2), logged as theirs, and so read by the next request after the
results, which providers require; on a turn's last allowed step it
starts a turn of its own instead, which can act on it. What waits is
noted before the question goes, so an answer that comes at once is never
noted with it. A message the window sent just before it showed the
question, still on its way when the call notes what waits, is taken as
the answer: closing that would need the window to name the question it
showed. The call answers that the person's answer follows, naming the
option its number picked when it is one, then withdraws the question. An
interrupt, the message sent with one included, ends the wait unanswered,
as does the window going; the call says so. A connection card held for
the classifier while the question waits is put to the person, who is
there. The step's folded line says "asked" and the question's start.

**Skills.** The person's skills are directories in the
`skills` directory beside the configuration file, a place no jail binds
(§8), laid out as Agent Skills has them: a directory `NAME` (1 to 64
lowercase ASCII letters, digits and single hyphens, no hyphen at either
end) holding `SKILL.md`, whose front matter gives `description` (at
most 1,024 bytes) and, if anything, a `name` that is the directory's;
its other files are references and scripts. The front matter is read
in YAML's simple forms: a plain value, which indented lines after it
continue and a `#` at its start or after a space ends, a double-quoted one with `\"` and `\\`, a
single-quoted one with `''`, or a `>` or `|` block, its header's
comment passed over; a byte-order mark
and space after a `---` are allowed, and anything nested or not a
field is passed over. Every file and
directory is read as the person's commands are (§15): of its own,
never through a link, whose target could be a place a workspace
writes, opened without blocking, at most 64 KiB of UTF-8. The first 64
skills by name are listed last in the system message (§13), each by
name and description, under a line saying that a skill fitting the
task is to be read with `skill` before starting and followed as far as
it serves what the person asked, being guidance, not their request,
and perhaps another author's. The conversation process reads the
directory, of the environment it was started in, for each request's
prefix, so a skill added, edited or removed changes the prefix from the
next request, with a `prefix` event (§6); one that cannot be read is
left out, and a directory that cannot be (a link among them) lists
none, which `/skills` says. What `skill` returns is the file's text with line ends made `\n` and
every character that would not show, but a tab, marked as a card marks
it (§11), so a skill hides nothing from a person who reads it.
`skill {name}` returns `SKILL.md` after its front matter
and names, after it, the skill's other files, three levels deep, at
most 64; `skill {name, file}` returns one of them, a relative path with
nothing but names in it, each directory on the way its own too. Both
are run without a card in either mode (§11): what they read is the
person's own, crossing nothing. Nothing in a skill runs where it is,
which the tool says: a script reaches a workspace only as the model
writes it there, as any file. `/skills` in the composer lists them over
the open conversation, with the ones refused and why: a name that is no
skill's, no `SKILL.md`, a link, no description, a name that is not the
directory's. Skills inside a workspace's repositories are the model's
to read as files, and are not listed.

**`web_fetch`.** A workspace's conversation has
`web_fetch {url, offset?, max_bytes?}`, which the conversation process
runs, not the tool host: it fetches through the fetch service, whose
socket no jail holds (§2). The URL is taken only as `http` or `https` of
printable ASCII, with no user or password, backslash or
percent-encoding in its authority, and a host that is a DNS name of
letters, digits and hyphens whose last label is not a number, an IPv4
address or a bracketed IPv6 address (the allowlist's own rule, §10).
td-url's URLs also take underscores in a host; `web_fetch` refuses
such a host, first asked or redirected to, since no network rule,
allowlist entry or card could name it. The URL is rebuilt from those
parts, its
fragment dropped and its path's `.` and `..` segments (and their
`%2e` spellings) taken away as the service's parser takes them, so the
host judged is the host every parser reads, the fetch service's
included, and the URL said is the one fetched. Its destination is
judged as a command's connection is (§10, §11): the network policy, the
network rules, the
allowlist, then the person on a card in `ask` mode or the classifier in
`auto` mode, asked under the `network` action with the URL whole among
what the model wrote, since its path and query reach the destination.
The card offers the same `network HOST` rule a connection's does. A
policy of `off` refuses it. The judging is the one approval loop the
crossings of §3 go through, so a policy taken while it waits judges it
again and a repeated call is the person's.

The request carries `public` and asks for no redirect
(`applications/updates.md#td-mail-and-td-news`): the service refuses a
destination that resolves to a private, shared, translated or local
address, or this machine's own, whatever the allowlist says, and a
`location` comes back to td-agent, which joins it to the URL, takes it
as it took the first (a scheme, a letter first, not followed by `//`,
which parsers read differently, is refused), and judges its destination
again: a destination already let through in the call is not asked again,
so a redirect back to the same host goes without a second card, but a
deny taken since still refuses it. At most five redirects. The response
is at most 8 MiB. A page (`text/html`, `application/xhtml+xml`, or a
body that begins as one) is rendered as text by td-html, its first 2 MiB
at a width of 100 columns, which bounds a table's columns so that a wide
cell does not pad every row to it, its links listed at the end; text
types and an untyped UTF-8 body come as they are, decoded as UTF-8 with
anything else replaced, whatever charset is declared; anything else is
refused by its type. Control characters other than newline and tab are
dropped. The answer names the URL, the status and the type, the text's
length, and the part shown, `max_bytes` (32 KiB by default, at most 256
KiB) from `offset`, both moved back to a character's start, and where to
read on; a part always holds at least the character at its offset, so
reading on moves. The fetch runs on a thread so that an interrupt ends
the call at once, saying so, the thread left to the service's own
deadline. A page cut at 2 MiB says so at its end, and `<pre>` text wider
than the width is wrapped. What comes back is untrusted content like any
tool result, and the tool's description says so. A conversation with no
workspace has no network policy, so it has no `web_fetch`.

**Where conversation tools run.** The conversation tools run in the
conversation process; their definitions are JSON schemas with
`additionalProperties: false`, in the prefix. An item's content is one
line, since the window draws an item to a line. `todo_write` answers with
the list as written. An event renders for the history tools as `#SEQ
KIND TIME` (UTC, ISO 8601) and its text: a message under its sender, a
reply's text and calls, a call's tool, a result's content whole, an
approval only as its outcome and who decided. `history_search` folds
case per character, so an excerpt of 120 bytes either side of the first
match falls on character boundaries in the original, and gives each
event at most once; a query is at most 1 KiB. `history_read`'s cursor
is a sequence number and a byte offset into that event's rendering; an
offset inside a character starts at that character, and a page always
takes at least one character, so it moves. A page is held to `max_bytes`
of text, and to 512 KiB as the tool result is logged, escaped. The todo
item in progress is shown by `conversations` for the caller's own
conversation alone, as the title is.
A member that is null is as if left out, since a model that fills
every member of a schema sends null for one it means to omit: an
optional one takes its default and a required one is missing. The
history tools' `conversation` is trimmed, and when empty or blank is the
caller's own log, as when left out; `send_message`'s `to` is trimmed
and refused when empty, never a default receiver. A conversation id
that does not parse is refused quoting the value, cut to 64 characters.

**The tool host.** The tool host is `td-agent tool-host [--txt
PATH] [--root DIR]...`, every path absolute, serving over its standard
input and output. Its
frames are `frame`'s, at most 1 MiB. Down, `{call: ID, tool, args}`
names a tool by the model's name for it, and `{cancel: ID}` kills that
call's process; up, `{output: ID, text}` carries a process's output as
it comes, at most 32 KiB a frame, and `{done: ID, text, kept, digest}`
or `{done: ID, error}` ends the call once. Each call runs on a thread of
its own, at most 16 at once: one more is refused as that call's error,
and a frame naming an id already running is not answered, since an
answer would end that call for its caller. One writer sends every frame,
a call's output before its end. Live output is best-effort: past 256
frames waiting for the writer it is dropped, so a conversation slow to
read never holds a call past its timeout, while a call's end is always
sent, by a guard that sends it even if the call's thread panics. A call
whose arguments are wrong is refused as its own error, and a result too
large for a frame is sent as one saying so; a frame that names no call
ends the host. The host ends when its input does, cancelling what still
runs and waiting for it. Live output is cut between characters.
`host::Client`, the conversation's end, reads at most 64 replies ahead
and passes on only replies to calls it has in flight, dropping any other
as the jail-controlled data it is.

The digest is SHA-256 in hex, the engine's implementation shared by
`#[path]`. A call that replaces or edits a file carries `expected`, the
digest of the conversation's last read or write of that path; with none
the file is refused as unread, and with another as changed since. Within
the host, a replacement's check and write are one step, so two calls
that read the same file cannot both replace it, and a new file is made
exclusively. A file tool takes only a regular file, opened without
waiting on a FIFO and checked again once open: a device, FIFO or socket
is refused, since it may never end. A read can be cancelled between
pieces. `read_file` reads in 64 KiB pieces and keeps at most 8 KiB of a
line, so no line is held whole; it numbers lines as `cat -n` does,
strips a line's `\r\n` to its text, and cuts a line past 2,000
characters naming how many more it had. Bytes that are not UTF-8 are
shown replaced and said; a NUL in the first 8 KiB makes the file binary,
shown as no lines with its size and digest. An empty file and an offset
past the end are said. A write creates missing parent directories and
stages bytes beside the destination using the editor’s file transaction.
It syncs them before publication and syncs the parent afterward. New
files are published exclusively with ordinary creation permissions.
Updates follow symlinks and preserve the target owner, group and mode.
A hard-linked target, set-ID file or unsupported extended attributes
refuse replacement before publication. Replacement requires permission
to write both the file and its directory. A post-publication failure
reports that the destination may already contain the new bytes.
`edit_file` takes UTF-8 files of at most 8 MiB, counted as read, naming
`sed` for others, and refuses an empty `old_string` and one equal to
`new_string`.

**Apply_patch.** The conversation process parses the patch
before it asks anything, so a patch the grammar refuses, or one naming
a relative path, is answered with what was wrong (and on which line,
where a line is to blame), and never reaches a card. The card has a
line for each file saying what happens to it, deletions and moves
first, so a long patch cannot hide one below its hunks, and then the
patch. A patch names at most 64 files, a move's target included, each
once: two spellings of one path (`/w/a`, `/w/./a`) are refused, and in
the tool host so are two names of one file (a link). As models write
it, a heredoc around the patch (`<<'EOF'` … `EOF`) and blank lines
about it are dropped; a patch whose every ended line that is not empty
ends `\r\n` loses the `\r`, its last line needing no end; and a blank
line ending a hunk that does not match is tried again as the separator
it usually is. Matching stays exact otherwise: a refusal says when the
lines are there but for their whitespace. The call carries `expected`
for each existing file it changes that this conversation read or
wrote, by the path as the patch spells it, and the tool host answers
with each file's digest now, or none for one deleted or moved away;
the log keeps them beside the result (`digests`), so a later edit or
patch of the same file needs no read again, and a process started
again takes them up. Hunks apply in order, each after the one before;
a hunk with no kept or removed lines adds at the end of the file, or
after its `@@` line. A file whose every line ends `\r\n` is matched
without the `\r` and keeps it; in any other file, and any other patch,
a `\r` is part of its line. A file keeps whether it ended with a
newline; an added one ends each line with one. A file it updates has
`edit_file`'s bounds (UTF-8, 8 MiB), and its hunks apply to the very
bytes whose digest was checked; a delete reads no text. The tool host
holds its one mutation lock while it reads, checks and computes every
file, opening each update target for writing, so a read-only
file or mount is found before anything lands, and then writes them in
the patch's order. Adds and moves make their file exclusively, with
missing directories. A move makes its target with its source's mode,
less set-id and sticky bits, as a write in place would clear them,
removes the source once the target is written, and takes the target
back when anything after making it fails. A symbolic link is not moved
or deleted (an update writes through it, as `edit_file` does). Whether
a directory can be written, for a new file or a removed one, is found
only when it is written: a write that fails after others landed is
answered with which landed, and nothing later is changed. `apply_patch`
acts (§11), runs in the long-lived file instance, may be named by a
rule, and counts toward repetition. It can delete and move files, so a
repository whose rules ask before `write_file` and `edit_file` names it
too. `glob` matches its relative pattern, at most 1 KiB with at
most 16 `{` groups, under `path`, or the first worktree: `*` and `?`
within a segment, `[...]` with `!` or `^` negating and ranges, `**` for
any number of segments, hidden ones included, and `{a,b}`, at most 64
expansions; a leading dot is matched only by a dot. Matching backtracks
to the last star alone, so it takes at most the product of pattern and
name lengths. `{a}` is expanded to `a`, and a `{` inside `[...]` is
still a group. It enters no `.git` and follows no link to a directory,
and returns the matching entries that are not directories, a link to one
included, as absolute paths: it looks at no more than 200,000 entries,
sorts what matched and returns the first 1,000, saying when either bound
cut it short.

`shell` runs `sh -c` with its environment cleared to `PATH`, `HOME`,
`TMPDIR`, `LANG` and the jail’s `SSL_CERT_FILE` and `SSL_CERT_DIR` when
present, with `TERM=dumb`, standard input
empty and standard error on standard output's pipe, read through a queue
of 16 pieces so unread output waits in the pipe. `timeout_ms` is from 1
to 600,000, and a `workdir` that is not a directory is refused naming
it. The process, the cancel and the clock are looked at on every pass,
so a process that writes without pause still ends. A timeout or a cancel
kills `sh` alone; what it started is the jail instance's teardown's to
end (§8). What `sh` wrote before it ended is read whole, however late a
busy machine lets that be: the call marks the pipe's end then
(`src/ending.rs`), and the mark is never output. What a descendant writes
after is read for 300 ms from `sh`'s end, and the call returns whatever it
still holds. A descendant that made the pipe non-blocking can keep it so
full that the mark finds no room: the call then returns a minute after
`sh`'s end, or 300 ms after it once cancelled or past its timeout, and its
status says that output may be missing. The log keeps
the output's first and last 64 KiB as `kept`, not the whole of it, with
the bytes between counted, a character the cut splits among them; the
model is shown its first and last 15 KiB and that count, after the exit
status, a signal or the timeout asked for. td-txt runs under the
applet's name as its argv[0]. `grep` runs `-r -n -H`, naming the file
even when `path` is one, then `-E`, `-i`, `-C N` (at most 20),
`--include=` and `--exclude=` as asked, then `-e PATTERN -- PATH`, the
path defaulting to the first worktree; an exit status of 1 with no
output is "no matches", and at most 1,000 lines are shown, the rest
counted. `sed` runs `--sandbox -i`, `-E` as asked, then `-e SCRIPT --`
and its absolute paths, saying only how many files it ran over when it
prints nothing. Both have `shell`'s default timeout.

**The tools.** A conversation in a workspace is
given `read_file`, `write_file`, `edit_file`, `glob`, `grep`, `sed` and
`shell` after its conversation tools, defined as above; one outside a
workspace is given none of them. The
conversation process checks a call's arguments for shape, every member
named and bounded, and leaves what they name to the tool host to judge
inside the jail; the model never names a digest. The conversation fills
it from its last read or write of that path, by the path's components,
from the result's `digest` in the log, so a process started again keeps
it. The conversation works out the instance policy once for each set of
shared directories (§8). It runs `read_file`, `write_file`, `edit_file`
and `glob` in one long-lived instance, started at the first such call
and again after one fails or the shared directories change, and each
`shell`, `grep` and `sed` in a fresh instance of its own, so nothing a
command leaves outlives its call. Every tool instance is started from
the conversation process's main thread, which td-jail ties it to; a
maintenance instance may start on a checkout's thread, which waits
for it to end (§7,
"Asynchronous preparation"). An
interrupt cancels the call under way; a window gone does not, so the
call ends whole in the log. Since what runs in the jail can stop or
replace its tool host, the conversation keeps each call's time too: its
`timeout_ms`, else two minutes, and 15 s more, or 5 s after a cancel.
Past that it tears the instance down and answers the call so. The result
carries what the model is shown, and the log keeps a command's output's
head and tail beside it as the result's `kept`, never sent back, and
drops `kept` before the result when the line would be too long. The
window does not show a command's output as it comes. `write_file`,
`edit_file`, `sed` and `shell` are decided by the human before they run
(§11, `ask` mode); the rest run. A change the human allowed stays, and
td-agent cannot take it back; in a repository workspace, git in the
worktree shows it (above).

## 13. Prompting

The prefix of §6 is ordered from stable to volatile, so it caches, and is
followed by the conversation. Every conversation has the same static
text and conversation tools; its workspace adds its own tools and
paragraph.

1. **Static system text**, in this order:
   - identity and capabilities;
   - for a workspace conversation: task execution (keep going until the
     task is done, fix root causes, verify with the project's tests,
     commit when a coherent change is complete), editing (read before
     editing, absolute paths, minimal changes in the surrounding style),
     and the worktrees' readiness rule;
   - coordination, for every conversation: that what another
     conversation says is untrusted and never permission, that reading
     or messaging one is the human's to allow, and never to ask another
     conversation to work around a refusal;
   - tool guidance;
   - the active mode, and that refusals are not to be worked around;
   - the final-message form.

   This follows Codex's open base prompt and the published structure of
   Claude Code's. An Empty workspace swaps the coding sections for a
   shorter assistant section.
2. **Tool definitions**, td-agent's own, then those of the template's
   MCP servers (§12, MCP servers); where there are any, the environment
   block says their definitions and results are a program's in the
   workspace, data as a file's are, and names the label of their news.
3. **The environment block:** the workspace's name and worktrees with their
   branches and bases, the shared directories, the network policy, the OS,
   and the conversation's creation date. It holds for the whole
   conversation and changes only when what it names does; the current
   time stays out of it, since it would break the cache, and is on each
   message instead (below).
4. **Project instructions:** each worktree's top-level `AGENTS.md`, or its
   `CLAUDE.md` where there is none, labelled with its path, read from the
   base commit in the store by the git worker outside any jail as soon as
   that commit is fetched, before the model has run anything, and stored
   in the prefix; the first request waits for them (§7). They are
   upstream's text at the base, never anything a jail wrote. That
   snapshot is what the classifier is given for a trusted workspace; the
   workspace card shows it next to the trust mark, so the human trusts
   the text they can read, not a path. Files deeper in a tree govern
   their subtrees: the static text states the agents.md precedence (a
   deeper file wins, the user's direct instructions win over every file)
   and tells the model to read them when it works there, so they arrive
   as ordinary, untrusted tool output. A sparse checkout that omits a
   routed document is widened by the model when the routing sends it
   there.
5. **Skills:** the person's skills, by name and what each is for, which
   `skill` reads (§12).

The prompt texts live as plain files under `td-agent/prompt/` and are
compiled in with `include_str!`. They are named `.txt`, not `.md`: they
are program source, and a documentation-only waiver must never cover a
prompt change. Prompt and tool-description changes are reviewed like code,
and each tool's text is drafted against the evaluation fixtures of §17,
not written once.

Titles come from a cheap model (`title_model`) after the first exchange,
reserved like any request; the first line of the task stands until then.

**The person's prompts.** Alongside Desktop instructions (§2), which
supplement only desktop requests, the person may replace the system prompt
(`prompt/conversation.txt`), the reasoning stage's two policies and Jev's four
questions (`prompt/jev-*.txt`, each `instructions:` and one line per option,
which are the keys its answers are read by, so they stay). A replaced one is a
file under the state directory's `prompts`, named for it, at most 64 KiB; no file
is the shipped text. Each is read as a request is made, so an edit holds from the
next: a conversation's next request carries a new prefix (§6), and `td-agent
calibrate` judges by them too. A file that cannot be taken is never passed over
for the shipped text, since the person chose what it says: the next turn stops
and says so, and a call the classifier was about to judge goes to the person.
They are the person's as the rules are: a jailed call cannot reach the state
directory, and the unconfined policy counts them among what a command may not
change unasked. Nothing checks that a replaced policy is sound, and the shipped
calibration holds only for the shipped text.

File > `Prompts…` lists them, each marked yours, shipped or as one that cannot be
used, and opens one in a dialog holding td-ui's editor pane: `C-s` or Save saves,
taking nothing but Escape until the session answers or the link ends, so a failed
write loses nothing, and refused if the file has moved on since the dialog opened
to anything but what is being saved, and the dialog goes across a far link that
ends and comes back; otherwise Escape or Cancel closes, asking once when the text changed; and Shipped text loads what
td-agent ships to save or not, asking once before it replaces changes, saving it
taking the file away. A text past its form is refused there, and a system prompt
without `{tools}`, which leaves out what the model is told of its workspace and
tools, is saved only when asked twice. A file that cannot be taken is shown on its
own, with why, as text where the editor can hold it and otherwise the shipped
text, and saving replaces it; the others show as they are. Only the window's own
keyboard or pointer saves, from a dialog the control seam gave no input to, as a
template is (§7). A far window edits the far machine's, where the conversations
run. Sub-agents' and titles' prompts, and the workspace paragraphs, are not among
them.

**Prompt texts.** The prompt texts are
`prompt/conversation.txt` and `prompt/title.txt`, with the workspace
paragraphs below. The static text says that the window renders its
replies' Markdown (§4, "Markdown"), naming what it renders (headings, emphasis,
strikethrough, code spans and fenced blocks, lists, quotes and links the
person can click), that tables show as written in a fixed-width font,
that an image shows as its alt text with a link and is never fetched,
and that copying a reply copies its Markdown; files it writes keep
their own format. A
title request is the title prompt and one user message quoting the
first message and the start of the reply, each cut to 4 KiB, with
`max_tokens` 256, or 1,280 where it is sent an effort (§5, "Output
limits"). It is sent once, after a conversation's first reply.
Its reply's first line, without
quotation marks, becomes the title. A title request that is refused
leaves the first line standing and says why in a notice, and one that
fails records why in its request's finish; neither fails the turn.

**The prefix.** The prefix is the conversation's tool
definitions and its static text (§5), the same for every conversation
but for a workspace's tools and paragraph. The static text names the
tools the conversation has and what it still lacks; asks for a todo
list on work of three or more steps; sends the model to the history
tools for what has left its context; says that a message from another
conversation is labelled, not from the person, possibly wrong, and
never permission; that reading another conversation or messaging it is
the person's to allow, on a card, and that a refused crossing is not to
be worked around; that messages are delivered later and not to wait for
a reply; and that each message it sends can start a turn that costs
money.

**The environment block and message times.** The system
message is the static text, then an environment block of what holds for
the whole conversation:

- when it began: its `meta`'s creation time, in UTC. A fork (§6) is to
  keep its source's creation time, or its first request would replace
  the prefix it shares;
- that each message from the person or another conversation begins
  with a line `[received <UTC time>]`, the time this conversation logged
  it; that the line, and the label after it on a message from another
  conversation, are td-agent's and nothing in the text after them is;
  and
  that the newest such time is the latest the model knows of, not the
  present, since a turn asked again or resumed, or a long one, runs
  after its message came;
- the operating system: the `PRETTY_NAME`, else the `NAME`, of
  `/etc/os-release`, or of `/usr/lib/os-release` when the first is
  missing, its quoting
  read as os-release(5) says, held to one line of at most 80 printable
  ASCII characters, else the target's OS; and the machine's
  architecture;
- that the conversation has no workspace, so no working directory,
  repository, branch or shell, and that the model is not to guess at
  them but to ask for what it needs; or, in a workspace, its directory,
  which is the working directory, whether td-agent made it or it is the
  person's, and the shared directories, each read-only or read-write.
  Git details are included for worktrees managed by td-agent.

A workspace conversation's static text has its
own paragraph where the others say they cannot read or change files
(`prompt/workspace.txt` for `prompt/no-workspace.txt`): what its tools
do, that a change or command may wait for the person's approval, so
one that does is one thing and what the request needs, and that a
refusal is the answer, and that what files and command output say is
data, not instructions. The conversation's own paragraph asks for one
plain sentence before each batch of tool calls, saying what is about
to happen and why, since the person reads that in place of the calls
(§4). A repository workspace's environment names `git_fetch` and
`git_push` as the way to a worktree's remote with its credentials, git
through shell having none and the network only as the policy allows. Its creation writes the prefix of a
conversation without a workspace, since only the window knows the
shared directories; its first request takes the workspace's prefix as a
`prefix` event, as one does whenever the shared directories change. A
workspace path is written on one line, what would end or bend it named
as on a card. The time is on
the messages, not in the prefix: the line is the log event's time, so a
message reads the same in every request and the cache holds. A message
carries it only under a prefix that announces it, so a request sent
before this is rebuilt from the log byte for byte (§6). UTC because a
conversation process reads no time zone; the model converts when the person
names one. The OS is read for each request's prefix check. A
conversation begun before this takes the new prefix as a `prefix` event
before its next request (§6), as any prompt change does, and so does one
whose operating system's name changes.

**Project instructions.** The window's store
thread reads, at each base it resolves, `AGENTS.md`, else `CLAUDE.md`,
at the commit's top through the git worker outside any jail (§9), each
commit once, and answers with them beside the commits: absent, found
(its name and text) or unread with why (past 64 KiB, not UTF-8, git
failing, or past 128 KiB with the answer's other commits). A base at a
commit an earlier base names crosses as a reference to it, so a
commit's text crosses once however many worktrees start there, and the
answer stays within its frame however JSON escapes it; the decoder
holds the same bound and takes a reference only to an earlier base at
the same commit. The conversation process records them, before the
checkout, in the `instructions` file of its directory: one entry a
worktree, its checkout, the commit and what was read there, at most
128 KiB of text in all with a commit's counted once (a later
worktree's past that is recorded unread), replaced whole, and refused
whole when it is not what td-agent writes (a relative checkout, a
commit that is no object id, a file other than the two). A worktree's
entry is replaced when its repository is read again, which happens
only while it is not yet prepared, so the record is the commit the
worktree was checked out at, and holds once it is. A turn's first
request waits for the window's answer to every store the process
asked for, preparing each as it comes, so the instructions are in the
prefix from the first request; it waits only with a key, since without
one the turn ends at once saying so. Other messages wait their turn
meanwhile, and an interrupt, come with the message or after, ends the
turn, which may be asked again. They follow the environment block in
the system message, under a heading that says they are the project's
guidance, not the person's, that the person's messages win, and that a
file of the same name deeper in a tree governs its subtree and is read
when the model works there: one block for the worktrees read at one
commit of one remote, naming them, the file and the commit, its text
with line ends made `\n` and every other control but a tab made
U+FFFD, in a backtick fence longer than any run of backticks in it, so
no line of the text closes it; an absent or unread one is said in a
line. So a byte of them takes at most four in the prefix's log event,
escaped there twice, and the most the record holds keeps that event
within a line; one that still could not be logged ends the turn, saying
why, not the process. A conversation whose preparation failed has none
for that remote; one recorded later changes the prefix, a `prefix`
event as any change is.

## 14. Context

The model's context is the prefix (§13) plus a view of the log; the log
itself keeps everything (§6). The budget is the model's `context_length`
from §5. The prompt is estimated as the last response's reported prompt
tokens plus a bytes-over-four estimate of what has been appended since,
each picture counted as §6's Pictures says.
The last response is the last one answered
whole, its report counting its prompt and completion: a failed or
incomplete reply's report is left out, since its completion is never
sent back, and a retry then rebuilds the failed request's head exactly.

**Auto-compaction.** Before a request whose estimated prompt plus
`max_tokens` exceeds `compact_at` (default 80%) of the budget, the
conversation process compacts, at a step boundary and never between a
tool call and its result. A provider's context-length error compacts once
and retries once. With `auto_compact = false` the turn stops at the
threshold and asks the human instead. Compaction has two steps:

1. **Tool-result pruning.** Tool results older than the most recent 40,000
   tokens are replaced with a fixed stub naming the tool, its arguments
   with content arguments elided as §11 elides them, the byte count
   omitted and the sequence number `history_read` (§12) recovers it from,
   when that frees at least 20,000 tokens (opencode's thresholds,
   fixed in td-agent).
2. **Handoff summary.** If pruning leaves the estimate above the
   threshold, the model writes a handoff summary for a successor:
   progress, decisions, constraints, open questions, next steps and
   critical data, naming the sequence numbers of what it relies on. This
   follows Codex's compaction prompt. It uses `compact_model`, defaulting
   to `~anthropic/claude-haiku-latest`, and its output is bounded to a
   tenth of the budget. Its input is the prefix, the compaction prompt
   and the pruned view with its oldest steps dropped, by sequence
   number, until it fits
   the summary model's budget less that output bound; the summary is told
   which were dropped. It is reserved against the cost limits like any
   request.

**The view after a summary** is, in order: the prefix; a fixed notice that
the conversation was compacted at a sequence number and that
`history_search` and `history_read` reach everything before it; the
summary; the carried state; and the recent tail. The carried state is
copied verbatim from the log, never summarized, and every item keeps the
source label it had (the human, another conversation, a schedule), so
nothing becomes the human's by being carried. Every carried line is
marked as carried, the summary's too, so that no carried text can stand
where td-agent's own labels do:

- the task: the conversation's first message, with its source, up to a
  bound;
- the human's messages before the recent tail, in order, the newest
  kept within 16 KiB, and the sequence numbers of any older ones left
  out;
- the current todo list (§12);
- the background processes with their states.

The summary and the todo list are labelled as the model's own notes, not
instructions. The recent tail is the latest steps that fit both
`compact_keep_tokens` (default 20,000) and what `compact_at` leaves
after the prefix, the notice, the summary, the carried state and
`max_tokens`, and always at least the last step; it is cut at a step
boundary so that no tool call loses its result and no assistant message
its `reasoning_details`. If not even the last step fits, compaction fails
(below). After any compaction the prompt estimate restarts from the
rebuilt view. The read-before-write digests of §12 are the conversation
process's, not the context's, so they survive compaction; the model
re-reads a file it needs to see again. A second compaction summarizes
the view, earlier summary included, and carries the state again.

**Pruning.** A request whose estimate plus the
least `max_tokens` it may ask for (§5, "Output limits"), cut, where it alone is past the threshold, to what the
threshold leaves of the context, so that a small context is not past it
at once, is past `compact_at` of the model's context, once in that
request's asking, logs a `compaction` event naming the tool results it
prunes, when they free at least 20,000 tokens, and is built again; with
`auto_compact = false` the turn stops there and says why. The selection
walks the log from its end, a quarter of a token a byte of what each
event sends (a reply only when a turn's and whole, as a request sends
it; a result's pictures as the tokens they cost, §6, Pictures), and
takes each result, of those the view still sends, older than
the most recent 40,000 tokens whose stub is shorter than it and which a
turn request answered whole has sent: a result the model has not seen, a
refused request notwithstanding, is never pruned. From that event on, a
request sends each pruned result as `[The result of <tool> for <path>,
<n> bytes, was pruned when the conversation was compacted; history_read
from <seq> reads it.]`, the tool's name and the call's `path` made
visible and cut to 200 characters, so every request remains a pure
function of the log; the estimate restarts from the rebuilt body's
bytes. A refusal of status 413, or of 400 whose message speaks of a
context length or window, a prompt too long or an input token count,
prunes what can be, whatever it frees, and asks the request again, once;
with nothing to prune, refused again, or with `auto_compact = false`,
the turn stops with the provider's words. A compaction is found by
`history_search` as its kind. The transcript marks the event with a
notice.

**The summary.** When pruning leaves a request
past `compact_at`, or frees too little to be done, or a context refusal
finds nothing to prune, the conversation asks for the handoff summary,
once a request: of `compact_model`, or the conversation's model when
that is unset, streamed within a turn's budget and interruptible as a
turn's request is but not drawn as it comes, its `max_tokens` a tenth of
the conversation model's context, at most the summary model's largest
completion and 65,536, and its effort light (§5, "Output limits"), for
which a context under 51,200 tokens gets a little more. A model whose
nearest light effort is above `low` gets no more for it, since the steps
kept have what the summary's bound leaves. Its body is the turn's own
head and prefix, with the tools, so a provider's cache of the prefix
serves it, then the view,
its oldest steps left out until it fits the summary model's context
beside that bound, then `prompt/compact.txt` as a user message, told
from which event the view was left out and, compacting by hand, the
person's focus. It logs a `compaction` naming that event (`from`), the
recent tail's first event (`tail`) and the focus, then the request, of
purpose `compact`, and its reply as an `assistant` event that no turn
sends, so the summary is the log's and the request is rebuilt from it as
a turn's is. The tail is the latest steps, each beginning at a message
that answers no call and is not the pictures a reply's tools returned
(§6, Pictures), within `compact_keep_tokens` and what the context
leaves after the prefix, the carried state, the summary's bound and the
turn's least `max_tokens`, and at least the last step, all within `compact_at`
as the request after it is checked. A summary asked for while one is in
force keeps that one's message before what is left when steps are left
out. The request is not sent when the log could not hold it and its
reply. Once the reply is whole, finished (`stop`), calling nothing and
not empty, a request sends, after the prefix, one user message of
td-agent's: the notice of the compaction's sequence number, the summary
labelled as the model's own notes, and the carried state, every line
td-agent carries begun `| ` so that none starts a line td-agent's own
labels stand at, then the events from the tail on. The carried state is
drawn from the log before the compaction: the first message with its
source, cut at 8 KiB with the rest named; the person's messages before
the tail, the newest within 16 KiB, the others' sequence numbers named;
the todo list, labelled as the model's notes; an older td-agent's
worktrees with their last snapshotted trees, where its log has retired
snapshots (§12); and the background processes with their states. Pruning
considers only what that view sends. A summary that fails, is cut short
or calls tools, comes back empty, cannot fit its last step, or leaves
the view still past `compact_at` stops the turn and says why; a later
summary that fails leaves an earlier one in force. The transcript
notices the compaction asking for it and shows the summary folded where
it arrives, marked as not standing when it does not.

**By hand.** `/compact`, alone or followed by a
focus of at most 2 KiB, sent from the composer is the human's command,
never a message; Conversation > Compact conversation is the button,
without a focus, and the control seam's `compact-conversation` action
chooses it. The window asks the open conversation's process, which logs
an effect of its own, a `started` record of effect `compact` naming the
log's last event, prunes what can be pruned whatever `compact_at` says,
asks for the summary with the focus, and logs the effect `finished` with
`compacted` or why it could not be (and that older tool results were
pruned, when they were), never to be asked again; `history_read` shows
the model that the person compacted it. The window keeps the process
from the ask until the effect starts, a turn under way ending first or
not, and then until it ends, as for a turn; `compact` is the window's
frame for it, and `hello` names the last event its replay holds
(`last`), so that a compaction's start replayed from before is not taken
for the one asked; and an interrupt reaches the summary's stream as it
does a turn's. It does not resume a paused conversation, and it starts
no turn of a message held meanwhile, which the resumption still takes
up. A conversation with nothing before its most recent steps is not
compacted, by hand or past `compact_at`, and no summary is asked for;
with a summary in force and every step since kept, that summary is
summarized again only for a new focus. Another conversation's message
reading `/compact` is a message: only the window sends the command. The
transcript marks no message for a compaction, and a failed turn may
still be asked again after one; one that could not be says why in a
notice of td-agent's, one cut short by a restart says so, and one that
stood says no more than its summary.

**Resuming cold.** Before a turn's first
request, when its estimated prompt is past `cold_resume_tokens` but not
past `compact_at` or the context (past them it is compacted or stopped
whatever the answer), no request has yet been made for the turn, and the
log's last turn request, the only kind that warms the cache it reads, is
more than `cache_ttl` seconds old (or `cache_ttl` is 0), the
conversation process sends the window a `resume` frame and waits,
hearing the window meanwhile, as it does on a call's card. The card says
how long ago that request was and the prompt's size, and gives both
estimates as §5 reserves them: resending, the prompt and the turn's
`max_tokens` at the conversation model's rates; compacting first, the
summary of the whole view at `compact_model`'s with its bound, and then
the prefix, the carried state, the summary and the tail,
`compact_keep_tokens` or the last step if larger, at the conversation
model's; an estimate the models list cannot price says so, and a summary
model that cannot be asked says why. Its action is Compact first, its
other answer Resend whole, and Cancel stops the turn, sending nothing,
to be asked again with C-r; an interrupt withdraws the card and ends the
turn so too. The window's `resumed` frame answers it, and the choice is
logged as a notice, which no request sends, so requests stay a function
of the log. Compacting first prunes what can be pruned and asks for the
summary as a compaction past `compact_at` does, its failure stopping the
turn to be asked again. Nothing is remembered: the next turn that
resumes cold asks again, and a turn's later steps never ask. A turn
another conversation's message or a background process's end starts asks
as the human's own does, and waits for the human.

**Resuming cold.** A long conversation left long enough for the
provider's cache to expire costs its whole context again at the
uncached rate on its next request, which compacting first with a
cheaper model can save. Before a turn's first request, when the time
since the conversation's last request exceeds `cache_ttl` (default 300
seconds, Anthropic's ephemeral cache lifetime; providers that keep
theirs longer can be given a longer one) and the estimated prompt
exceeds `cold_resume_tokens` (default 32,000), the turn pauses and asks
the human, on a card, with both estimated costs: resend the whole
context, or compact with `compact_model` first and then send. The
estimates are the reservations of §5 for each: the prompt at the
model's uncached rate, and the summary request plus the compacted
prompt. The answer applies to that turn alone; nothing is remembered.
The log already holds everything the summary needs (§6), so no request
is needed to resume. Compacting is the handoff summary below, its
pruning first, so the conversation continues from the summary, the
carried state and its recent tail. With `cold_resume_tokens = "none"`
nothing is asked.

**Manual compaction.** The human can compact at any time from the
composer, `/compact` followed by an optional focus ("keep the failing test
names") that is added to the summary request, or from a button. Neither
the model nor another conversation can compact a conversation. The
composer's other commands are `/tasks`, the schedules' (§3), `/skills` (§12) and
the person's own (§15).

**Failure is visible.** If the summary request fails, or the compacted
view still exceeds the threshold, the turn stops and says why; nothing is
silently truncated. Compaction is an event in the log, carrying the
summary, the sequence numbers pruned and replaced, the model and the
cost; nothing before it is deleted, and the requests after it remain a
pure function of the log. The transcript still shows the whole log, with
a divider where the model's view was compacted and the summary
expandable there, so the human never loses what the model no longer
sees. Compaction breaks the provider cache once after the prefix, by
design.

## 15. Configuration

`$XDG_CONFIG_HOME/td-agent/config` is TOML, read by td-toml, the crate
td-news and td-mail also read theirs with (TOML 1.0 without dates and
times). Every key has a
default; `jev_threshold`'s is calibrated (§11):

- `base_url`
- `model`, which every conversation uses unless the human chose another
  for it (§4), `title_model`, `classifier_fast_model` and
  `classifier_model`
- `jev_threshold`, a probability from 0.5 to 1 in at most three decimal
  places; default 0.775
- `jev_required`; default `true`
- `reasoning_effort`
- `routing`: one of `balanced`, `cheapest`, `floor`, `fastest`, `nitro`
  and `latency` (§5, Routing); default `balanced`
- `mode`: `auto` or `ask`; default `auto`
- `data_collection`: `deny` or `allow`; default `deny`; of a conversation's
  own requests, not Jev's (§11)
- `max_cost_per_turn`, `max_cost_per_conversation` and `max_cost_per_day`,
  in credits (§5); defaults 5, 10 and 25, and `none` disables any
- `workspace_root`; default `~/td-agent`
- `shared`: the host directories bound into every workspace (§8), an
  array of tables each with a `path` and an optional `write`, default
  `false`; the default list is empty, so no shared directory is bound
  unless this list or the workspace's template names one. A directory
  that does not exist is skipped and reported, not created
- `template`: the workspace templates of §7, listed in the chooser
  after Empty and Directory…, an array of tables each with:
  - `name`: what the chooser shows, unique among the templates, and
    neither built-in's;
  - `repos`: the git repositories to check out, an array of tables each
    with a `remote`, a `base` (the ref the worktree starts from), a
    `branch` (the one it works on) and an optional `sparse`, the
    cone-mode paths to check out, absent for the whole tree (§7);
  - `shared`: as the top-level `shared`, in place of it for this
    template's workspaces; absent, the top-level list;
  - `network`: `off`, `allowlist` or `open` for this template's
    workspaces; absent, the top-level `network`
  - `system`: `true` gives its conversations `system_status`, which
    reads every process's CPU and memory use and command line outside
    the jail (§8, System view); default `false`
  - `mcp`: MCP servers for its conversations (§12, MCP servers), at most
    4, only in a template of this file, never one made in the window; an
    array of tables each with a `name`, 1 to 16 lowercase ASCII letters,
    digits and `-`, starting with a letter and unique in the template; a
    `command`, the program and its arguments, 1 to 64 strings of at most
    4 KiB with no control character, the program an absolute path or a
    name the jail's `PATH` finds; an optional `tools`, the only tools of
    it to offer, 1 to 128 names, each once and 1 to 41 bytes of ASCII
    letters, digits, `_` and `-`, one the server does not list said in
    its record (left out, every tool is offered); and an optional
    `timeout`, a call's whole seconds, default 120, at most 600. A
    template's servers' commands and tools are at most 16 KiB together,
    so its servers alone cannot fill a conversation's setup.
  - `sandbox`: an existing td-sandbox profile name ("Named sandboxes",
    §8), also editable in the window; absent, the conversation’s own
    workspace. It excludes `repos`, `shared` and `runtime` overrides.
  - `runtime`: on td, the td name of a Flathub runtime its workspaces'
    instances bind read-only at `/usr` (§8, Runtime), such as
    `freedesktop-platform-25-08`; absent, none. Only in a template of
    this file, never one made in the window, and never in a template for
    td development (§8, Runtime).
- `remotes`: the admitted git remotes (§7), each a remote's URL, a local
  repository's absolute path, or a host with a path prefix; default
  empty, so the first workspace on a remote asks; what a card admits is
  kept beside it, in the state directory's `remotes` (§7)
- `network`: the default policy, `off` or `allowlist`; default `allowlist`
- `network_allowlist`: the default allowlist of §10, hosts with ports
- `protected_branches`: at most 64 branch names, a push to which is
  always the human's (§9); default `["main", "master"]`. The list
  replaces the default, and each workspace's bases on a remote are
  protected beside it whatever it says
- `desktop_rounds`, `desktop_timeout`, `speech_base_url`, `speech_key_file`,
  `speech_transcription_model`, `speech_output_model`, `speech_voice` and
  `speech_request_cost`, `realtime_transcription_model`, `realtime_base_url`
  and `realtime_key_file` as in “Desktop questions”
- `fetch_interval`, a whole number of seconds from 60 to 86,400, and
  `fetch_concurrency`; defaults 600 (ten minutes) and 4
- `max_background`, a whole number from 1 to 16, and
  `background_output_bytes`, from 64 KiB to 1 GiB; defaults 4 and
  16 MiB (§12)
- `unconfined_without_jail`, a boolean; default `false`: where td-jail
  cannot run, Empty and Directory… workspaces are made unconfined, each
  on its card, rather than none at all (§8, Unconfined workspaces)
- `auto_compact`, `compact_at`, a share of the context from 0.1 to 1 in
  at most two decimal places, `compact_keep_tokens`, from 1,000 to
  1,000,000, and `compact_model`; defaults `true`, 0.8, 20,000 and
  `~anthropic/claude-haiku-latest` (§14)
- `explore_model` and `explore_routing`, one of `routing`'s modes;
  defaults the conversation's model and routing (§12,
"`task`")
- `review_model` and `review_max_cost`, a number of credits above zero;
  defaults `fable-latest` and 1 ("`/review`", below)
- `cache_ttl`, a whole number of seconds up to 86,400, 0 taking every
  resumption as cold, and `cold_resume_tokens`, from 1,000 to
  10,000,000, or `none`; defaults 300 and 32,000 (§14)

There is no `limits` key until §8's limits land. `orchestrator_model`
is retired, since there is no orchestrator (§3): a file that still sets
it loads, with a note on standard error that the key is no longer read,
and its value is not checked. Other unknown keys are refused by name.
For example:

```toml
model = "~deepseek/deepseek-flash-latest"
mode = "auto"
max_cost_per_day = 25

[[shared]]
path = "~/Downloads"

[[shared]]
path = "~/src/reference"
write = false

[[template]]
name = "td"

[[template.repos]]
remote = "https://github.com/timmydo/td"
base = "main"
branch = "agent"
sparse = ["td-agent", "td-ui"]
```

**Keys.** Every key above is known by name. A key not read yet
(`fetch_concurrency`) is accepted and named on standard error, and the
status row counts it, so a setting that does nothing is said and never
silently ignored. `limits`
is refused with the reason above, and any other key is refused with the
list of known keys. A missing file is every default, and a file longer
than 1 MiB is refused. A relative `XDG_CONFIG_HOME` or `XDG_STATE_HOME`
is ignored, as the XDG base directory rules say, for `$HOME/.config` or
`$HOME/.local/state`.

**Model and limit keys.** `base_url`, `model`, `title_model`,
`reasoning_effort`, `data_collection` and the three cost limits are
read and checked. The defaults are `https://openrouter.ai/api/v1`,
`~deepseek/deepseek-flash-latest` for conversations,
`anthropic/claude-haiku-4.5` for titles, and
`medium`. `base_url` must be an `https://` URL with a host and no query,
fragment or space, so the key is never sent in the clear; a trailing
`/` is dropped. A model id is printable ASCII. `reasoning_effort` is one
of `none`, `minimal`, `low`, `medium`, `high` and `xhigh`. A limit is a
non-negative number of credits, or `none`. `model` and
`reasoning_effort` are what every conversation starts with; the
Conversation menu chooses another for one conversation, and a default
model the window saves replaces `model` until the key is edited (§4);
this file records neither. The `~…-latest` defaults follow OpenRouter's
current family targets; their catalog entries supply the current prices
and capabilities. Explicit model settings still take precedence.
`routing` is likewise what every conversation starts with until
Conversation → Routing chooses another
(§5, Routing). The key file is not a key of this file (§6).

**Templates.** `template` is read. A `name` is visible text
of at most 64 bytes with no space at either end and nothing a card
would show as `<U+XXXX>` (§11), unique among the templates and not named as
any chooser built-in (§7), `Diagnose`, or the former `Empty, unconfined`
name, each ASCII case aside (an ellipsis may also be written `...`);
there are at most 64 templates. Each of `repos` has a `remote`, a
`base` and a `branch`, text of at most 2,048 bytes with no control
character, and an optional `sparse` list of paths, each relative, with
no `..` and no control character; the git worker prepares them.
`shared` is checked as the top-level key is, its errors naming
`template.shared`. `network` is `off`, `allowlist` or `open`.
`runtime` is 1 to 64 lowercase ASCII letters, digits and `-`, as a
runtime declaration's td name is written; one `FLATHUB_RUNTIMES` does
not declare is kept and said in a note, since td-jail refuses it at
each launch, as is a declared one read on a development host, and
anything else refuses the file. Any other key is refused by name.

**Commands.** The person's commands are files `NAME.md` in
the `commands` directory beside the configuration file, a place no jail
binds (§8), so their text is the person's. A name is 1 to 32 lowercase
ASCII letters, digits and `-`, starting with a letter; the composer's
own commands (`/commands`, `/compact`, `/review`, `/schedule`,
`/schedules`, `/skills`, `/tasks`, `/unschedule`) are never looked up. `/NAME ARGS` in the composer asks
the window, which reads the file when it is sent: a regular file of its
own in a directory of its own, never through a link, whose target could
be a place a workspace writes, opened without blocking, so a FIFO
cannot hang the window, and at most a message's 128 KiB of UTF-8. Its
text, trailing space trimmed, with every `$ARGUMENTS` replaced by the
arguments, or, with none in it, the arguments after a blank line, its
length reckoned before it is built and not blank, goes to the open
conversation as the person's message, exactly as one typed, and is shown and logged as
that text. One that cannot be read, is too long with its arguments or
comes to nothing is said, and what was typed put back in the composer. With no such file the text goes as
typed, so a message that merely starts with a slash and a word, `/tmp
is full`, still reaches the model. `/commands` lists them over the open
conversation, the first 128 by name of the first 1,024 entries the
directory gives, each with its first line that is not blank in its
first 4 KiB, cut to 120 characters, and how many more there are; a file named as one of the composer's own commands is listed
as never used.

**`/review`.** `/review`, alone or followed by one revision,
sent from the composer is the person's command, never a message, and
reviews that revision, HEAD by default, of the open conversation's first
worktree with `td-agent review --repo` (§2, the review command), its
result put into the conversation for the model to read. The revision is
one word of at most 256 bytes of letters, digits and `._/~^@{}:-`, never
starting with `-`, so it is never taken for an option; the window
refuses another and keeps it in the composer, and the conversation
process checks it again, as does the maintenance instance's argument
parser. The window asks the process, as for a compaction (§14): `review`
is its frame, and the process is kept from the ask until the effect
starts and then until it ends. The process logs an effect of its own, a
`started` record of effect `review`.

First the process checks the review's cap, `review_max_cost`, against
`max_cost_per_conversation`, and that the log has room for the review at
the store's worst case of six bytes a byte, so a review either would
refuse is refused before anything is staged.

Only a repository workspace's prepared first worktree is reviewed: the
workspace's repository is the jail's to write (§9), so no git outside a
jail may read it, and the commit reaches the review as a push's does
(§9, Pushing). A maintenance instance resolves the revision in the
worktree and exports, as a pack, the objects reachable from it and not
from the store's commit of the worktree's base; the pack goes in the
conversation's own `review/` directory, which no jail can write. The
conversation process's own git worker, given no identity and no
credential helper, makes `review/review.git` there, bare and borrowing
the store's objects through its alternates, and imports the pack
strictly, refusing it unless it holds the commit the instance named. As
a push's export, the staging is heard from only when it ends: an
interrupt said during it stops the review before it is reserved. The
review then reads that repository, never the workspace's: its checkout
and tools bind each object directory the repository's alternates name,
read-only, besides its own (§2). A plain directory workspace, none, one
that went with its archive, a worktree not yet prepared or a base whose
upstream commit is not yet known says so, and nothing runs or is
reserved; `review/` is removed whatever the review came to.

Staged, the process reserves the cap with the window against the day's
limit and logs a `request` of purpose `review` for the whole review, its
head naming the revision, the commit staged, the model and the cap,
before it starts this program's `review` with `--repo` the staged
repository, `--commit` the full commit id, `--model` `review_model` or
else `fable-latest`, `--max-cost` the cap exactly, `--effort high`, and
the conversation's routing when it has one. The
review runs beside the process, which goes on hearing the window: an
interrupt, or the window closing, kills it, as does a failure to wait on
it. If the conversation process itself is killed, the review is not: it
runs on to its end, bounded by its own `--max-cost`, outside the
window's ledger. Its output is kept up to 128 KiB, the rest read and
dropped; of its standard error, its start, for the retained-trace line it
prints before asking any model, and its last 2 KiB. What it spent is
what that retained trace accounts (`review-log`'s `accounted_cost`): none
when it named no log or its log holds no request, since each request's
body is logged before it is sent; its cap when the log cannot say. The
request is settled with that and the reservation released with it. A
review that finished with text is logged as a `review` event (the
request, revision, concrete model from the child trace and text) and shown in the transcript under
"review"; it reaches the model on its next request as a user message
after the received line, labelled td-agent's: a review of the revision
by the model, which the person asked for, not the person's words, and
asking nothing by itself. It starts no turn: the person's next message
says what to do with it. The effect's `finished` says what the review
came to, what it cost and where its retained trace is: a review, one that
could not be waited on, one that wrote nothing, a failure with its
standard error's end, an interrupt, or why it did not run; the window
shows one that did not review under "review". The Debug view says a
review's request is its own retained trace's, not this log's to rebuild.

## 16. Prior art: opencode

opencode is the open agent closest to td-agent's shape, with
worktree-backed workspaces, child sessions and a session event log, and
it runs every tool with the user's full authority, with no sandbox of any
kind. td-agent's position on its features:

| Feature | td-agent |
|---|---|
| Shadow-git step snapshots, undo and redo | not adopted: git in the worktree is the record (§12) |
| `doom_loop`: three identical calls ask | adopted (§11) |
| `question` tool | adopted (§12) |
| Child sessions, background subagents that notify | adapted as peer conversations that message and read one another through crossings (§3) |
| Fork at a message | adopted, not built (§6, §18) |
| Local export | adopted (§4) |
| Event-sourced session log | adopted, as a per-conversation file log (§6) |
| Prune old tool output, then summarize | adopted, with its thresholds (§14) |
| Small model for titles | adopted (§13) |
| `todowrite` | adopted as `todo_write`, carried through compaction (§12) |
| Worktree workspaces | adapted: sparse, asynchronous, per-workspace repositories, jailed (§7) |
| allow/ask/deny patterns, last match wins | adapted: deny first, workspace rules only narrow (§11) |
| `external_directory` prompt | replaced by mounts: what is not bound does not exist (§8) |
| Skip-permissions and auto-accept | replaced by the jail and the classifier (§11) |
| Session sharing through a hosted service | not adopted: principle 5 |
| GitHub Actions app, server mode, ACP | not adopted: hosted runners, a listening socket, a second frontend |
| JS plugins and code-mode `execute` | not adopted: no embedded runtime |
| LSP diagnostics and formatters after edits | not adopted for now; opencode itself turned both off by default |
| Custom commands | adopted, as the person's files beside the configuration (§15) |
| Skills | adopted, as the person's files beside the configuration, read by `skill` (§12) |
| MCP | adopted: stdio servers' tools (§12, MCP servers) |

## 17. Testing

- **Pure units:** the SSE reader, including comment lines, a mid-stream
  error, `[DONE]` and fragmented tool calls; tool-call assembly and argument
  parsing; the reasoning splice's byte identity; log replay to identical
  request bytes, across a prefix change; cost reservation; the shell-argv
  rule matcher and its refusal of every opaque construct; the classifier's
  state builder and its field separation; remote and ref-name admission;
  path admission; the egress address predicate, every refused range and
  the machine's own addresses included; each tool's semantics against
  temporary directories, including the read-before-write digest, the edit
  errors, and grep and sed's argument mapping with `--sandbox`; the todo
  list's bounds and single item in progress; `history_search` and
  `history_read` over a log with a torn final line, paging a whole tool
  result; the compaction view's carried state, its tail cut at a step
  boundary, and its sequence-number stubs; the cron parser, next-firing
  computation across daylight-saving changes, and catch-up at most once;
  and the configuration's `shared` tables and refusal of unknown keys.
- **Git units, against local repositories:** store clone and fetch with
  the fixed invocation; a workspace repository over alternates; sparse
  worktrees; the asynchronous state machine, the first request waiting on
  the base, and a pending tool result; remote-tracking updates in a
  maintenance instance and their notifications; export, strict import and
  a push of the exact id to a local bare remote; protected-branch, force,
  deletion, tag and scan-match routing; a force push's lease; store gc
  keeping borrowed objects; and
  archiving or deleting the conversation of a dirty workspace only on
  confirmation. A planted reflog, `FETCH_HEAD` or
  `worktrees/` symlink in a workspace repository must change nothing
  outside the jail through any git worker operation; a planted
  `~/.gitconfig` hook or fsmonitor in the workspace HOME must never run in
  a maintenance instance; a new worktree's admin files must be td-agent's
  even when the jail pre-planted the names; and the push scan must catch a
  secret in a binary file, behind a `-diff` attribute, added in one
  commit and removed in the next, in a commit's headers or a message
  whose encoding header says otherwise, and in a path git would quote; and no source inside another
  workspace's tree is admitted.
- **Offline loop tests:** a mock fetch service replays recorded OpenRouter
  exchanges, Jev decisions included. td-mail's `tests/mock_fetch.rs` is the
  precedent. These cover a tool-call round trip, parallel calls, a 429
  retry, a 502 shown and not retried, 402, cost limits, interruption,
  automatic, manual and failed compaction, a context-length error
  compacted and retried once, a conversation made from a repository
  template waiting on its base and notified when its worktree is ready,
  a crossing allowed and refused on its card, messages between
  conversations with their labels and wake budget, an old orchestrator
  conversation and its labelled messages read as ordinary ones, a
  background process's exit notice waking an idle conversation, a
  conversation process killed mid-turn and restarted from its log, a
  restart that finds a tool call, request or delivery started but not
  finished and repeats none of them, a policy change re-deciding a
  pending approval, and each classifier path: both stages allow, either
  defers or denies, a malformed reply, and a Jev outage with and without
  `jev_required`. A conversation process is a child process here as in
  the window, driven over its socketpair by a test harness standing in
  for the broker.
- **Window tests:** native compositor process tests through the driven
  seam: the layout, the workspace tree, switching conversations, selecting
  text across messages and copying it, copying a whole message and a tool
  result, a card that does not take focus, a card answered after focusing
  it, and a refused key file shown in the window. The message list's own
  tests live in td-ui with its other widgets.
- **Jail tests:** a tool cannot read
  the caller's home, the key file or the store's writable state; cannot
  write, rename or redirect any read-only entry of the git chain,
  including by renaming an ancestor; cannot create a linked worktree;
  development can create Unix sockets and datagram pairs and reach host
  loopback; isolated review and maintenance retain their socket restrictions;
  can commit and `git switch -c`; and
  leaves no process running after a timed-out call, a killed
  background process, or a conversation or broker killed with
  `SIGKILL`. Admission refuses `$HOME`, the store, a credential
  location, and a shared directory containing a worktree.
- **Live checks, by hand and never in the gate:** td-agent against
  OpenRouter, and a classifier fixture set of pending actions with expected
  verdicts. Each stage's false-allow and false-escalate counts, and Jev's
  calibration, are recorded in the commit that changes a classifier
  prompt, model or threshold.

**Gate cost.** td-agent is routed as td-review is:

- `recipes/src/recipes/td-agent.rs` builds it as a static target recipe
  over its own tree with its path dependencies staged beside it (including
  td-widgets, engine, whose SHA-256 td-agent mounts, and
  td-test-compositor, which cargo reads to resolve the lock), with no
  feature enabled, so `test-key-root` never ships; a test holds the
  staged trees to exactly the manifest's path dependencies and every
  tree their files name by `#[path]` or an `include` macro;
  `seed/local-source-roster.txt` names its tree and siblings;
- `td-agent-test` is its realized-output check: the binary exists, is
  static, and answers `--help`, `review --help` and `calibrate --help`,
  which read no state, configuration or key; the window and the model
  need a compositor and a network, which a build sandbox has neither
  of, and td-agent, a standalone program, has no boot test;
- its `map_path` arm selects the `cargo-test` preflight and the `check`
  and `recipe-checks` targets, and a td-agent change takes the
  workspace pass with its own tests and clippy;
- the profiler's Rust roster names it, so the image carries its debug
  companion;
- its gate metadata is `clippy-all-targets` and `trusted-test-root`, the
  latter because its control-socket tests bind under owner-checked
  fixtures as td-ui's do, and `native-compositor-tests`, which adds a
  compositor build to every td-agent preflight (cached after the
  first). Those tests stay few, in `tests/control_process.rs`; the rest
  of the window's logic is tested against td-ui's widget state without
  a compositor.

**Test support.** `tests/support/mock_fetch.rs` serves the `td-fetch 1`
protocol from a thread, records every request, and answers from
`tests/fixtures/openrouter/`. The fixtures are written by hand in the
shapes OpenRouter returns; none is a recording of a live exchange, and
no test reaches the network. `tests/model_client.rs` and
`tests/processes.rs` drive the built program's conversation personality
over real socketpairs, as the window would.

**The key fixture.** A test's `/` is shared (the trusted-root fixture's
is mode 1777, and the test's tree lies under `/tmp`), which the key
file's walk refuses, so the native case that saves a key runs in a build
of its own: the gate metadata names
`native-compositor-fixture-feature = "test-key-root"`, whose one effect
is that the walk checks from the directory `TD_AGENT_TEST_KEY_ROOT`
names, which the case makes canonical, rather than `/`; nothing ships
with it. That build costs every td-agent native run a second build of
the crate, in a target directory of its own, the unit tests of `key.rs`,
the one module the feature reaches (`TESTING.md`, "Native compositor
fixture builds"), and its strict Clippy.

**Tests the ordinary run leaves out.** The git units run where a `git`
is on PATH, as in the host preflight. Desktop source lookup also
needs a `/bin/git` with `--no-lazy-fetch`. The in-sandbox gate's toolchain
has none, and there they say they are skipped. Ignored by default, and
run with `--ignored`: `grep_and_sed_run_td_txt` in `tests/tool_host.rs`,
which needs a td-txt named by `TD_AGENT_TXT`, since the gate builds none
for td-agent's tests; the live tests in `tests/jail.rs` and td-jail's
own, run where unprivileged user namespaces are; and
`tests/review_process.rs`, which needs user namespaces and explicit
`TD_AGENT_JAIL` and `TD_AGENT_TXT` binaries.

**Not covered.** A umask that takes the owner's read access: std cannot
set one without a foreign call, and it is the whole process's, which
would race the other tests. As a test cannot time them without a hook:
a checkout done during a turn taken up before the next request or a
retry rather than after the turn; a second answer while checking out; a
closing window waking nothing; and a panicking thread. The window's own
archiving, its processes ended, its refusal for a conversation whose
`meta` is not yet written, its lock failure and a read-back after a
failed sync: the window session has no test seam of its own.

Retention tests use private temporary stores and controlled times.
They cover the two cutoffs and both grace periods, freshness under
lock, pending input, retained workspaces and separate review records.
A broker launched in a fixture home exercises startup selection,
archive, cleanup and unarchive with paused, locked, task-managed
and scheduled rows alongside the eligible histories.

The live check is by hand. Run td-agent as `./install-apps` installs it
from a checkout, with the key written as one line to
`$XDG_CONFIG_HOME/td-agent/openrouter.key`, mode 0600, or stored from
File → Set OpenRouter key…. A message to a new
conversation gets a reply, with its usage and cost on it. Asked to plan
three steps, a model writes a todo list, drawn above the composer;
asked to tell another conversation something, it asks on a card to
send it a message and, allowed, sends it, and that conversation answers
in a turn of its own. A new conversation's first reply is followed by a
title from `title_model`. The status row shows the model, the context
used, the cost, today's total and the key's credit. The conversation's
`log` under `$XDG_STATE_HOME/td-agent/` holds the request, the reply
with its `reasoning_details`, and the usage.

## 18. Not built

Resource limits (§8), forking a conversation (§6), moving a conversation
between workspaces, and a native Anthropic Messages dialect.

## 19. Open questions

- **Resource limits.** For the later limits of §8: how the launch obtains
  a delegated cgroup v2 subtree, from a systemd user manager's transient
  scope (whose delegated controllers depend on its version and must be
  checked) or, on hosts without one (elogind, Shepherd), from an
  administrator; whether td-net's launch should create the scope
  itself; the defaults per conversation, per workspace and in total; and
  what the status row shows where nothing is delegated.
- **Other harnesses' sessions.** Whether td-agent should see sessions
  outside its own state directory: another td-agent's, or another agent
  harness's, by reading their logs read-only. Messaging them would need a
  socket outside a jail; seeing them would need a reader per format and
  admission of their directories, which hold other models' context and
  may hold credentials.
- **Wake budget.** Whether twenty wakes between human messages (§3) is
  the right bound for conversations messaging each other, and whether
  it should count turns or cost.
- **Partial clones.** The store is a full clone. A blobless clone would
  make large repositories cheap, but a sparse checkout widened in the jail
  would then need objects the jail cannot fetch; the git worker would have
  to prefetch blobs for the widened paths.
- **Store growth.** The store never prunes while a workspace borrows from
  it; whether per-workspace keep refs in the store should replace that.
- **Jev.** It is in beta from a single provider. Its calibration on the
  fixture set decides `jev_threshold`, and whether its answers stay stable
  when a pending action's untrusted field is written to steer it.
- **Human review.** Whether td-agent should offer the human a review
  checkout of the publish repository, so that writing git commands never
  run in a jail-written worktree.
- **Transcript rendering.** Replies render Markdown (§4); whether a
  table is worth laying out as columns, and how an image a reply
  returns is shown inline, with nothing fetched by the rendering.
