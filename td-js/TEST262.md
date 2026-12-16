# Running test262

The test-only source pin is [tc39/test262 at e4a5a93](https://codeload.github.com/tc39/test262/tar.gz/e4a5a93b463b02653ce963c58c9fabbfaec528d3).
This is a separate conformance check. It runs only when explicitly
selected with the corpus present. The ordinary offline test suite
checks the ledger format and runner behavior. Neither the default
Cargo tests nor the branch gate fetch or run the upstream suite.

The archive SHA-256 is
`9577d5235b5f38144c056913818fb391c93b8aa00b3cdb9697e93434f4298bf6`.
It enters no shipped output. The runner has no network access of its
own. Verify the downloaded archive against the pin before unpacking it.

Set `TD_TEST262_ROOT` to the absolute path of the extracted directory
containing `harness` and `test`. Run from the repository root.

```text
cargo test --release --manifest-path td-js/Cargo.toml pinned_suite -- --ignored --nocapture
```

The runner reads all JavaScript inputs into memory. It checks the
SHA-256 of the sorted relative paths and their bytes before executing
any of them. Each path and payload has a big-endian u64 byte length
prefix. The verified in-memory files supply both the harness and tests.
For a pin update, verify the new archive and change the URL, archive
digest, extracted digest in `src/tests/test262.rs` and expectations
together. Check that the new front matter still uses the supported
inline lists, block lists and negative fields.

Each test runs in a fresh realm for each mode. Raw files skip the
harness. Other files run assert.js, sta.js, the async completion
helper when requested and the test's includes, each as a separate
script. Parse negatives never execute. Runtime negatives require a
matching exception prototype. Modules resolve relative fixture names
only inside the verified corpus, reusing the same identity for the
entry and any self-import. Resolution negatives require a matching
error during linking, before executing a module body. Dynamic imports
use the same resolver. Each reply is a separate host task, limited to
1024 tasks per mode and the original host deadline.
The syntax and compilation precheck
and the executing realm get separate 64 MiB budgets. Each task starts with one
million fuel. A mode shares up to 63 further million-fuel slices
across harness scripts, the entry and all imports. Suspension past
that allowance counts as a limit. This allows exhaustive Unicode
checks to build subjects of over a million code points in JavaScript.
An overall deadline of 16,384 host polls bounds work even during
native callbacks. Worker order does not affect the ledger.

`test262.expected` groups cases by directory. Each space-separated
token after the path represents one included file in bytewise filename
order. Characters within a token represent sloppy then strict execution,
or just the requested mode for onlyStrict, noStrict, raw and module.
Fixtures, intl402, staging and features excluded by DESIGN.md are
outside the comparison. Use `TD_TEST262_SHOW` with a path substring
to see filenames and outcomes, including unchanged cases.

| Code | Outcome |
| --- | --- |
| P | Met the test's expectation |
| U | Unsupported syntax |
| S | Unexpected syntax error |
| M | Deferred module proposal or feature |
| H | Harness or include failed |
| F | Failed execution or wrong negative outcome |
| A | Missing, repeated or failed async completion |
| L | Execution or storage limit |

A fault or panic stops the check. A change in any outcome fails it.
To capture the new results during a deliberate update, set
`TD_TEST262_RECORD` to a fresh absolute filename in agent scratch.
This writes a candidate ledger and still checks the committed one.
Inspect the reported changes, update the ledger, and rerun without
recording. Ordinary offline tests exercise the metadata parser, host
and mode selection without the corpus.
