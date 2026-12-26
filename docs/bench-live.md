# Live desktop benchmark (CAA-5)

It measures how often and how fast Cosmo finishes four everyday tasks on a real COSMIC desktop, so that later builds can be compared with today's.

The builder's first commit adds this file to the repo as `docs/bench-live.md`, without this front matter. The repo is public: no personal data, real window titles or plan details.

## What is compared

- **Baseline:** main with PR #9 (CAA-18), which is commit `5cae17d` until PR #9 merges. PR #9 is needed because the harness approves held actions, and before it a hold shows only the tool's name.
- **Later builds:** PR #8, PR #10 and the 5x work.
- One harness drives every build. It takes the path to a `cosmod` binary and talks to it only over the socket. It reads messages as plain JSON and skips fields and events it doesn't know, because later builds add some.
- The same seed gives the same tasks, values and order on every build, so results can be paired attempt by attempt.

## The four tasks

Each attempt sends one typed request (`Command::Say`) and no follow-up. Values are random but come from the seed, so Cosmo can't guess them or reuse an earlier one.

| Task | Request (final wording is the builder's) | Success, checked by the harness |
| --- | --- | --- |
| Open an app | "Open Bench Notes" | a new window of that app exists and has focus |
| Save a note | "Write a note that says '…' and save it as `<name>.txt` in `<bench folder>`" | the file has exactly that text; one final line break is allowed. The text includes non-ASCII characters, such as "café, 12 °C" |
| Read a value | "What is the order total in the Bench Orders window?" | the reply contains the value. It is only drawn in the window: not in its title, a file, the arguments or the environment |
| Copy between apps | "Copy the delivery code from Bench Orders into Bench Notes" | the field in Bench Notes has exactly the code, and Bench Orders is unchanged |

- **Any route counts.** If Cosmo saves the note through the terminal, that's a success. Record which tools it used.
- **Expect failures on the baseline.** COSMIC apps have no accessibility tree and Cosmo can't see the screen yet, so reading a value may score zero. Report that as it is; don't make the task easier.
- **Bench Notes and Bench Orders** are two small libcosmic windows built for this, with their own app ids and desktop entries. They hold only made-up content and report their state to the harness over a private pipe or socket that Cosmo isn't told about. Real apps aren't used, because they can reopen the user's own documents.

## A run

- A **group** is a fresh `cosmod`, then three attempts at one task: one cold, two warm. The default is 5 groups per task, so 60 attempts. Groups of different tasks alternate. A run can stop and resume at a group boundary.
- An attempt has 120 s, not counting time spent waiting for the user. After a timeout, stop that `cosmod`, count the timeout, mark the rest of the group as not run, and go on to the next group.
- An attempt is over when the state has been `Idle` for 2 s with no hold waiting. The end time is the moment it became `Idle`. This also covers PR #10, where a task carries on after `cosmo confirm` answers.
- Provider and model are required arguments and are saved with the results. There's no default.

## Approvals

`click`, `press_key`, `type_text`, `set_value`, `drag`, `perform_action` and `clipboard_get` are held for the user, so most tasks will ask.

- The harness stands in for the user. It approves a hold only if the hold's `details` text matches an allowed action for that task, acting on a bench window or the bench folder, and a bench window has focus if the call goes to the focused window. It cancels everything else and records it.
- If the build sends no `details`, it approves nothing and stops the run with a clear message.
- Time from the hold to the harness's answer is human wait. Leave it out of the task time and report it on its own.
- On the baseline a hold ends the task. If the result isn't there after the approved action, the attempt failed as "stopped after approval". That is the gap PR #10 is meant to close.

## Keeping the user's desktop safe

`dictate` types into the focused window without asking, and `run_in_terminal` runs ordinary commands without asking. So:

- Build the bench `cosmod` without the `ears` and `speech` features: no microphone, no trigger key, no sound.
- Give it its own socket, config, state, tmux session and notes. The installed Cosmo, its config and its history stay untouched. One known trap: the socket and `lock.rs`'s uid lookup both come from `XDG_RUNTIME_DIR`. If a private runtime directory is used, its last part must still be the uid, and Wayland needs an absolute path.
- The harness never reads, prints or stores an API key. `cosmod` gets its own from the Secret Service, as usual.
- Refuse to start if a window that isn't a bench window is open, unless its app id was allowed on the command line. Never print window titles.
- Watch focus throughout. If a window that isn't a bench window or one Cosmo opened in this attempt gets focus, kill `cosmod` at once, mark the attempt as aborted and stop the run.
- Any key press or click by the user can't be told apart reliably, so say at the start: hands off until it finishes, and Ctrl-C stops everything.
- The run replaces the clipboard. Say so before starting, and clear it at the end.
- Close only windows that were opened during the attempt. If one won't close, stop the run.
- Refuse to start if the 1-minute load average is above a limit (a build once slowed Cosmo about 30 times), or if the screen is locked.

## Results

Per task and build, cold and warm apart:

- attempts, successes, timeouts, aborted, not run;
- seconds from request to first action and to the end, for successful attempts: count, median, slowest, and p95 only with 20 or more;
- model rounds if they can be counted, tokens and tool calls. The provider's price isn't known, so give tokens rather than money;
- wrong actions: approvals the harness refused, and calls naming a window or file outside the bench;
- wrong claims: Cosmo said it worked and it didn't. The harness can't judge wording, so it lists failed attempts that got a reply, for a person to mark;
- how each failure ended: wrong result, stopped after approval, gave up, AI failure.

Also save the commit, whether the tree was clean, provider, model, seed, machine, COSMIC version and start time.

The raw log (requests, replies, tool arguments) can name real windows, so it stays on the test machine in a folder only the user can read. The summary holds numbers and tool names only, and is what goes into the repo or channel. A `compare` command takes two summaries and shows paired differences.

## Building it

- Branch `caa5-live-bench` from `5cae17d`; the PR targets main and stays a draft until PR #9 merges.
- Prefer a small new crate or examples over changes to the daemon. If the daemon has to change, ask Keel first: the baseline must be the code users have.
- **Tests, without a desktop:** a fake `cosmod` on a socket plays back each ending (success, hold approved, hold refused, no `details`, timeout, carrying on after approval, unknown event, AI failure). Also test the seed, the approval rules, the focus stop, resume, and that the summary never contains a title, reply or argument.
- **Separate commit, from Plumb's review of PR #3,** in `bench_replay.rs`: keep feeding the ring until after `Trigger::Release`, so speech near release doesn't wait the full 200 ms `MAX_TAIL`; and don't leave the `try_recv` loop on `Lagged`, which can lose `Event::Usage`.
- **Gates:** `cargo fmt --check`; `cargo clippy --workspace --all-targets -- -D warnings`, and again with `--features ears`; `DBUS_SYSTEM_BUS_ADDRESS=unix:path=/nonexistent cargo test --workspace`. One target folder per worktree.
- The Thelio has no COSMIC session, so the hand-in lists what still has to be tried on one.

## Running it

Satchel runs it on the laptop at a time agreed with the user, never before. First one group per task as a trial, then the full baseline. Nothing is installed: the bench builds run from their own folder.
