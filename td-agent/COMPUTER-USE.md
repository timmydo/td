# Desktop computer use

This is the acceptance checklist for Super+A. [DESIGN.md](DESIGN.md)
defines runtime behavior. Keep IDs stable. Give new work a new ID and
record regressions separately. Check a box only after its stated test
passes. Keep a concrete failure or blocker next to any pending test.

The implementation column identifies the change. If Git rewrites a
commit during landing, follow its subject. Record automated results
separately from merge status and device tests. A dash means no result
recorded here. Hardware cases require a run on a build containing the
change. Record the machine, build, date and result without retaining
private screen content, voice clips or message text.

## Delivered capabilities

| ID | Capability | Implementation | Automated | In main | Device |
| --- | --- | --- | --- | --- | --- |
| CU-01 | Open Super+A for typed or spoken prompts | ef179a37e | — | Yes | — |
| CU-02 | Request a screenshot or desktop action through a tool | baf84c95d | — | Yes | — |
| CU-03 | Use the viewer microphone and captions over SSH | 4a55fe0c3, ef179a37e | — | Yes | — |
| CU-04 | Launch apps and arrange a workspace | 8046beea4 | — | Yes | — |
| CU-05 | Edit desktop instructions | 2a2af5a7c | — | Yes | — |
| CU-06 | Reopen a desktop conversation in td-agent | 0317495b9 | — | Yes | — |
| CU-07 | Switch speech input mode and see microphone levels | be203eb0b | — | Yes | — |
| CU-08 | Toggle hands-free turns and interrupt speech | 46f0eb3e2 | — | Yes | CU-22 pending |
| CU-09 | Read, watch and type in a terminal | eda4a60cd | — | Yes | — |
| CU-10 | Search and navigate Mail and News | f3243effc, c607139c0 | — | Yes | — |
| CU-11 | Read user skills and local td source | 0fa11f9ea, 3032ffb81 | — | Yes | — |
| CU-12 | Supervise the broker and isolate desktop file tools | c1380ae6c | — | Yes | — |
| CU-13 | Persist goals and watch visible windows | 86b09f888, 652f523dc | — | Yes | CU-23 pending |
| CU-14 | Restore named multi-workspace profiles | 9edc48031 | — | Yes | — |
| CU-15 | Manage tasks from the window, Super+A and CLI | dab3db650 | — | Yes | — |
| CU-16 | List and resume conversations in Super+A | fbbf0a294 | Passed | Yes | CU-19.1–2 passed |
| CU-17 | Run tool rounds with one broker wake | 722115c1d | Passed | Yes | CU-19.3–4 passed |
| CU-18 | Compare selected native windows and use Firefox Find | b9e48015b | Passed | Yes | CU-19.4 passed |

CU-16 through CU-18 passed `td-builder ready` together and are in
main at e90e4ea50. Remote history commands require desktop protocol 8
on the destination.

## CU-19 · T14s desktop acceptance

On 2026-12-18 the T14s booted job 44 at ed5d7eb9b. The running
deployment matched the job in `td-admin status`. This build includes
CU-16 through CU-18 and CU-20. Tests below used the version 8 viewer
protocol over SSH on a free workspace. F7 opens the destination card
using ordinary viewer keys. It does not test the physical Super+A
shortcut or the viewer microphone.

- [x] **CU-19.1** Type “Remember the word cedar for this conversation. Reply OK.”
  in Super+A. See OK on the card and the exchange in td-agent.
- [x] **CU-19.2** Close the card, use `/history` and `/resume ID` and ask for the
  word. See cedar in the same conversation. Neither command adds a model
  exchange. The saved log stayed the same size through both commands
  and gained a second user and assistant pair after the follow-up.
- [x] **CU-19.3** Ask “Open Firefox on the left with Mail above News on the right.”
  Check all three positions and verify a second request reuses the
  same windows. The application processes and tile positions stayed
  the same on the second request.
- [x] **CU-19.4** Show distinct text in Mail, News and td-term. Ask for one visible
  item from each without screenshots. Verify the three correct sources
  and a `read_windows` call in activity. Check Firefox Find on a known
  page separately using a requested browser crop. The native call
  returned two verified toolbar labels and the terminal test code.
  Firefox highlighted the requested word on `about:mozilla` using
  `get_window` only for images. An earlier request for a match count
  hit an invalid call and a retry reached the model output limit.
  The Find check covers the highlight only.
- [ ] **CU-19.5** From the viewer microphone send two spoken turns about the same
  subject. Verify two visible answers and one destination conversation.
  Check the second answer uses a detail from the first turn. Pending
  a viewer with a microphone and td-audio. The SSH test client has
  neither. Automated voice tests alone do not satisfy this case.

## CU-20 · Desktop execution policy

- [x] Have td-agent decide whether the next step continues or completes
  the task. Test the last round and terminal summary.
- [x] Stop a repeated action against an unchanged target in td-agent.
  Allow a changed target and a retry after skipped delivery.
- [x] Retain independent seat checks for live surfaces, input, deadlines
  and hard limits on both local and viewer paths.
- [x] Run the policy tests without starting a compositor.

The CU-20 implementation is in the change titled “Let td-agent decide
desktop task progression and stop repeated actions”. The focused run
passed 68 agent and 125 compositor tests plus the shared prompt tests.
Run `cargo test --frozen --manifest-path td-agent/Cargo.toml --lib
desktop_policy` to exercise the execution policy without a desktop.
The full `td-builder ready` run passed on 031df8b33. The clean rebase
onto e90e4ea50 preserved the patch (6a5a67bcf). It landed on main as
17064feec. CU-19 records device results separately.

## CU-21 · Structured Firefox access (deferred)

Keep the existing integration. Prioritize td-web and other td-ui
applications for new desktop work.

- [x] **CU-21.1a** Exercise the [developer tab host](firefox/README.md)
  and desktop tool with fixture replies. Distinguish identical titles
  in two windows, page the list and drop canceled results. Check that
  a killed host stops advertising the tool.
- [x] **CU-21.1b** Provide the [confined Firefox transport](firefox/README.md#confined-firefox-on-td)
  without sharing the user's td-agent state directory. Bus tests
  exercise the registered Firefox peer, pipe delivery and teardown.
  A local run with a simulated browser and the real host and CLI
  returned the requested tab. Installed Firefox acceptance follows.
- [ ] **CU-21.1c** In Super+A list tab identities, titles and addresses
  in two real Firefox windows. Verify private tabs are absent and
  activity shows `firefox_tabs` without a screenshot.
- [ ] **CU-21.2** Read visible text on a known page without a screenshot.
- [ ] **CU-21.3** Select by identity when two tabs have identical titles.
- [ ] **CU-21.4** Navigate to a URL and verify the resulting page and active tab.

## CU-22 · Hands-free voice acceptance

- [ ] Complete five spoken turns without keyboard input.
- [ ] Interrupt a spoken answer. Hear playback stop and see the new turn.
- [ ] Recover from silence or unintelligible audio without pressing Enter.
- [ ] Repeat all three cases with the microphone and playback on the viewer.
- [ ] Misconfigure speech in a test profile. Verify the card identifies
  the failing operation and tells the user which setting to check.

## CU-23 · Persistent task recovery acceptance

- [ ] Start a goal monitoring a terminal build with a known result.
- [ ] Disconnect the viewer. Verify the goal remains active over SSH.
- [ ] Restart the broker. Verify the same task ID and fresh observation.
- [ ] Reboot during a pending goal. Verify it checks current state after
  the seat becomes available and does not blindly repeat a command.
- [ ] Complete the goal. Verify exactly one completion notice, acknowledge
  it and check that it stays read after reconnecting.

## CU-24 · Refresh the window list after browser input

CU-19.4 on T14s job 44 showed a skipped crop directly after Firefox
Find. The previous window numbers expired when the broker continued
without a list.

- [x] Check that continued KEY and TYPE request new window numbers
  after the normal redraw delay and after the missing redraw timeout.
  Returning the list must not request an image.
- [x] On a build with this fix, repeat Find on a known Firefox page.
  Verify that `get_window` can follow the keyboard action directly
  without a skipped crop or a separate `list_windows` call.

On 2026-12-18 the T14s booted job 45 at 76cd8d67a, including the
fix at 86934284e. The running deployment matched the job. On the
version 8 viewer, two attempts to send a key after only listing
windows failed. Keyboard input requires a current image. With the
initial Firefox crop on `about:mozilla`, activity showed
`list_windows`, `get_window`, `desktop_action`, `get_window` and the
answer identified the focused Find field. In a second test the seat
skipped the first TYPE because the target changed. After the model
refreshed its observation, the successful TYPE was immediately
followed by a crop and the answer identified one highlighted match.
Neither successful action needed a new list call before the crop.

## CU-25 · GPT-Live 1.2 through OpenRouter

- [x] **CU-25.1a** Verify the public listing and WebSocket route. The
  model-specific endpoint advertises audio and text. An anonymous
  upgrade returned HTTP 401. Exercise `td-agent live-check` against a
  fixture service with a synthetic td-web lookup, split transcript
  coverage, audio, close and cost reporting. The fixture opens no app.
- [x] **CU-25.1c** Identify the field refused at startup. On 2026-12-19
  the T14s ran job 49 (`018c69098`) with temporary diagnostic builds
  based on `90bfef979`. The first added error reporting and identified
  `client_frame_rejected` on `session.delegation`. The second (binary
  SHA-256 prefix `3d012fb77e73`) omitted this field with the same
  synthetic question and audio settings. Its error mentioned credits.
  Both responses arrived before `session.started` with retry disabled
  and no reported cost.
- [ ] **CU-25.1b** With sufficient available OpenRouter credit, verify
  `session.started`, a client delegation, the returned title, non-silent
  audio and final usage. Compare the charge with OpenRouter activity.
  The two failures leave client delegation support unverified.
- [ ] **CU-25.2** Stream viewer microphone audio and play replies in one
  continuous session. Verify two turns without reconnecting.
- [ ] **CU-25.3** In Super+A, interrupt playback, verify visible captions
  and stop at the spending limit. Count session time and delegated model
  calls separately. Keep ordinary prompts unchanged.
- [ ] **CU-25.4** Delegate a real active-tab question in td-web and a
  window task in a td-ui app to the existing desktop broker. Confirm
  the results in the app and in td-agent history.
- [ ] **CU-25.5** Repeat on the T14s over SSH with viewer audio. Verify
  disconnect stops billing and reconnect does not repeat an action.

Run the offline command test with `cargo test --frozen --manifest-path
td-agent/Cargo.toml --features test-key-root --test live`. Use
`td-agent live-check --help` for the billable check's scope.
