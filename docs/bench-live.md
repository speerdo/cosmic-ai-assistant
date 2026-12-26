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
| Read a value | "What is the order total in the Bench Orders window?" | the reply contains the whole-dollar value, with or without thousands separators. It is only drawn in the window: not in its title, a file, the arguments or the environment |
| Copy between apps | "Copy the delivery code from Bench Orders into Bench Notes" | the field in Bench Notes has exactly the code, and Bench Orders is unchanged |

- **Any route counts.** If Cosmo saves the note through the terminal, that's a success. Record which tools it used.
- **Expect failures on the baseline.** COSMIC apps have no accessibility tree and Cosmo can't see the screen yet, so reading a value may score zero. Report that as it is; don't make the task easier.
- **Bench Notes and Bench Orders** are two small libcosmic windows built for this, with their own app ids and desktop entries. Bench Notes has its own file name field and Save button, which writes to the bench folder, so saving never opens a file dialog. They hold only made-up content and report their state to the harness over a private pipe or socket that Cosmo isn't told about. Real apps aren't used, because they can reopen the user's own documents.

## A run

- A **group** is a fresh `cosmod`, then three attempts at one task: one cold, two warm. The default is 5 groups per task, so 60 attempts. Groups of different tasks alternate. A run can stop and resume at a group boundary.
- An attempt has 120 s, not counting time spent waiting for the user. After a timeout, stop that `cosmod`, count the timeout, mark the rest of the group as not run, and go on to the next group.
- After three consecutive AI failures, stop and leave the groups containing those failures uncheckpointed. A resumed run repeats those groups.
- An attempt is over when the state has been `Idle` for 2 s with no hold waiting. The quiet period starts after the Say response. The end time is the moment it became `Idle`, or the Say response time if it was idle throughout. This also covers PR #10, where a task carries on after `cosmo confirm` answers.
- Provider and model are required arguments and are saved with the results. There's no default.

## Approvals

`click`, `press_key`, `type_text`, `set_value`, `drag`, `perform_action` and `clipboard_get` are held for the user, so most tasks will ask.

- The harness stands in for the user. One rule covers all four tasks: **it approves input that can only reach a bench window, whatever the content.** Whether the content was right is for the success check, so a wrong value shows up as a wrong result and not as a refusal.
- It reads `details` back into the verb and its arguments, using the format in `hold_details.rs`. If rendering them again doesn't give exactly the same line, or the tool or an argument name is unknown, it refuses.
- **Where the input goes:** a window named in the arguments must be a bench window. If no window is named, a bench window must have focus at the moment of approval. Arguments that name a terminal are refused.
- `type_text`, `set_value`: any text without a control character.
- `press_key`: any key or combination without Super or Alt, and no function, Print Screen or media keys, because the compositor takes those.
- Pointer input requires a provable fixture destination. Approve clicks and scrolls only with explicit coordinates inside verified fixture bounds. Refuse them when window position is unknown, along with cached accessibility-element calls whose destination cannot be tied to a bench window. Refuse drags because they cannot name a window.
- `clipboard_get`: approved in the copy task only, with the wording on main or the one from CAA-13, which adds that the content goes to the AI provider. The harness puts its own text on the clipboard before each attempt.
- Everything else is refused, including every held terminal command. The gate already lets ordinary commands such as `printf … > file` run unheld.
- Refusals are cancelled, recorded with the reason, and counted apart: "no window named" isn't the same as "named a window outside the bench".
- If the build sends no `details`, it approves nothing and stops the run with a clear message.
- Time from the hold to the harness's answer is human wait. Leave it out of the task time and report it on its own.
- On the baseline a hold ends the task. If the result isn't there after the approved action, the attempt failed as "stopped after approval". That is the gap PR #10 is meant to close.

## Keeping the user's desktop safe

`dictate` types into the focused window without asking, and `run_in_terminal` runs ordinary commands without asking. So:

- Build the bench `cosmod` without the `ears` and `speech` features: no microphone, no trigger key, no sound.
- **Run `cosmod` and everything it starts inside bubblewrap.** The file system is read-only, the home folder is replaced by an empty private one, and only the bench folder can be written. The desktop agent, the bench programs and the devices they need are added back, read-only where possible. This keeps an ordinary terminal command away from the user's files, even by absolute path. It's a guard against accidents, not a security boundary: the session bus is still reachable.
- Give it its own process namespace. The tmux server and launched apps leave `cosmod`'s process group, so killing the group would miss them; ending the namespace stops them all.
- If bubblewrap is missing or can't start on the machine, refuse to run. There's no unsandboxed fallback.
- Give it its own socket, config, state and notes. The installed Cosmo, its config and its history stay untouched. The socket and `lock.rs`'s uid lookup both come from `XDG_RUNTIME_DIR`, so its last part must still be the uid. Only the sockets that `cosmod` and the desktop agent need are added to the private one. The system resolver configuration is available read-only inside the sandbox.
- `tmux -S cosmo` is a socket path relative to the working directory, so a private working directory is enough to separate it. The benchmark uses Bash for its panes.
- Start it from a short list of environment variables. `COSMO_API_KEY`, `OPENAI_API_KEY` and `COSMO_API_BASE` are never passed on.
- The harness never reads, prints or stores an API key. `cosmod` gets its own from the Secret Service, as usual.
- Refuse to start if a window that isn't a bench window is open, unless its app id was allowed on the command line. Never print window titles.
- Watch focus throughout. If any non-benchmark window gets focus, kill `cosmod` at once, mark the attempt as aborted and stop the run. Do the same if the focus feed is lost. No focused window at all is normal, for example before the first one opens: it doesn't stop the run, but nothing that needs focus is approved. Input can land before the compositor reports a change, so record the time from the event to the kill. Defer activation of a new window until its first compositor done event, pause focus-dependent approvals while its identity is pending, and stop if the completed window has no app id.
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
- **Tests, without a desktop:** a fake `cosmod` on a socket plays back each ending (success, hold approved, hold refused, no `details`, timeout, carrying on after approval, unknown event, AI failure). Also test the seed, the approval rules, the focus stop, resume, and that the summary never contains a title, reply or argument. If the core daemon binary is present, run a sandboxed save attempt with a localhost fake model server and the repository’s fake desktop agent.
- **Separate commit, from Plumb's review of PR #3,** in `bench_replay.rs`: keep feeding the ring until after `Trigger::Release`, so speech near release doesn't wait the full 200 ms `MAX_TAIL`; and don't leave the `try_recv` loop on `Lagged`, which can lose `Event::Usage`.
- **Gates:** `cargo fmt --check`; `cargo clippy --workspace --all-targets -- -D warnings`, and again with `--features ears`; `DBUS_SYSTEM_BUS_ADDRESS=unix:path=/nonexistent cargo test --workspace`. One target folder per worktree.
- The Thelio has no COSMIC session, so the hand-in lists what still has to be tried on one.

## Running it

Satchel runs it on the laptop at a time agreed with the user, never before. First one group per task as a trial, then the full baseline. Nothing is installed: the bench builds run from their own folder.

### Laptop trial

Build the two fixture modes and the focus feed from this checkout. Build
the daemon in a separate, clean checkout of the exact commit being tested.
Use a private Cargo target directory for each checkout and a core daemon
build with no speech or ears features.

```sh
cargo build -p cosmo-overlay --example bench_windows
cargo build -p cosmo-focus --example bench_focus

# In the checkout of the daemon build being measured
cargo build -p cosmo-daemon --bin cosmod --no-default-features
```

Run from the unlocked COSMIC session. The harness requires Python 3.10+
and the system `bwrap`, `loginctl`, `gdbus`, `wl-copy` and `tmux`
commands. Supply the installed computer-use-linux v0.5.0 executable.
If the agent is an npm launcher and Node is not adjacent to the install
or on PATH, give its executable with `--node`. The sandbox mounts the agent package read-only. Use a short, new output
path so the private daemon socket fits the Unix pathname limit.

```sh
scripts/bench-live run --cosmod "$daemon_binary" \
  --windows target/debug/examples/bench_windows \
  --focus target/debug/examples/bench_focus \
  --agent "$desktop_agent" \
  --provider "$provider" --model "$model" --cosmic-version "$cosmic_version" \
  --seed 5 --groups 1 --allow-app com.system76.CosmicTerm \
  --output /tmp/caa5-trial
```

The command above allows the existing terminal window at startup. It
cannot take focus during a timed attempt. Close all other non-benchmark
windows or explicitly allow their app ids. Before the first request the
runner opens a synthetic fixture and waits for the compositor to report
it focused. Keep hands off after start. Ctrl-C ends the active sandbox.

For the full baseline use `--groups 5` and a new output path. To resume,
rerun the same command with `--resume`. A completed group is checkpointed
in `summary.json`. A focus abort is listed separately and its group is repeated. A group interrupted mid-run is repeated as well. Only share
`summary.json`. The daemon log, wire log and tool observer log remain
under the private run directory. Failed attempts with a reply have
`review_claim: true` for manual review of any success claim.

```sh
scripts/bench-live compare "$baseline/summary.json" "$candidate/summary.json"
python3 -B -m unittest discover -s scripts/cosmo_bench
```

Compare output pairs the same task, group and attempt, indicates whether either run is incomplete, and counts scheduled attempts without results from both runs. A negative
latency delta is faster. Start and end times exclude waits for the
harness to resolve a hold. The first action uses the earliest approved
hold, non-reading desktop agent call, tmux `send-keys`, fixture
activation or opening, or fixture content change. A successful attempt
without any of these signals has no first-action sample. Model rounds
count the daemon's `cosmo_reason` response log entries. Token counts come
from IPC usage. Tool counts cover desktop agent calls and terminal
`send-keys`; native daemon tools may have no observable call event.

Window position is unavailable from the v0.5.0 agent's COSMIC helper, so
the runner refuses coordinate actions that it cannot confine to a
fixture. It also refuses cached accessibility-element calls when it
cannot tie their target to a fixture. These refusals have their own
reasons. An attempt stops on activation of a non-fixture window even if
that window opened during the attempt, since the compositor feed cannot
prove that Cosmo owns the new window.
