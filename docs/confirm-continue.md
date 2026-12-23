# Carrying on after a confirmation (CAA-13, design)

Today a hold ends the task, and a confirmed call runs with no new lock check,
and its output never reaches the model. This is the plan to change that.

## 1. What is saved

In memory, one record per hold, next to the gate's parked call (tool and exact
arguments): the history generation (bumped when the history is cleared), the
time left, whether the request was typed or spoken, the loop's round and
repeat counts (so the caps cover the whole task) and the target (§2). The
messages are already in the history.

Nothing goes to disk. A restart loses the hold, the record and the history, so
nothing can run afterwards and `cosmo confirm` answers "no pending hold".

## 2. The target, and the check before the call

Recorded at the hold and compared just before the call. On any difference, or
if it can't be read, the call doesn't run and the user is told why.

| Held call | Target | Not checked |
| --- | --- | --- |
| `run_in_terminal` | Cosmo's tmux pane: id, running command, directory, cursor line. Screen focus is irrelevant | what it can't see: shell variables, aliases |
| `dictate`, and agent input that names no window | the focused window: compositor identifier (to add to `cosmo-focus`), app id, title | what is under the point or element |
| agent input that names a window (`window_id`, `app_id`, …) | that window in `list_windows`: id, app id, title | the same |
| `clipboard_get` | a hash of the clipboard, taken locally at the hold | nothing |
| any other held tool | treated as focused-window | its real target |

Agent input is `click`, `drag`, `type_text`, `press_key`, `set_value` and
`perform_action`. Content inside a window can change under the same title
(a moved button, another text field); seeing that needs CAA-8 and CAA-9.

Also at that moment: a locked screen runs nothing, the gate's verdict is taken
again (so screen tools need `Unlocked`), and a hold past 120 s is refused.

## 3. `cosmo confirm` and focus

The check stays exact: these calls run only while the recorded window is the
focused one. If it isn't when the approval arrives, Cosmo shows "Switch back
to <app>" and waits up to 10 s for the user to do so, then gives up. Stop or a
new instruction ends the wait. Cosmo never moves focus itself, and no window
is exempt. The overlay button takes no keyboard focus and a held-key "confirm"
moves none, so neither waits (to verify on a real session).

**This bends your "changed means cancelled" rule by those 10 s.** The strict
alternative is that `cosmo confirm` refuses focused-window holds, leaving only
the button and the key.

## 4. When `cosmo confirm` returns

After the action, with the same response as today. The task then carries on in
the background: overlay and speech get its reply or next hold as usual. The
new CLI stays connected and prints events until the task ends or holds again.
Older clients print the outcome and exit; older overlays and applets already
handle the events. A refused call answers with the existing `AlreadyGone {
reason }`. A spoken or typed "yes" behaves the same way.

The result replaces "HELD" in the history as it came from the tool. It passes
through the same `execute`, so the same filters and per-tool limits apply.

## 5. What else can happen

| Event | While held | While the confirmed call runs | After the task resumes |
| --- | --- | --- | --- |
| New instruction (including a question the model must answer) | hold and record dropped | call finishes and is recorded; no resume | task replaced |
| Volume, player, time or date | no effect | no effect | no effect |
| Stop | hold and record dropped | cut, "outcome unknown" | task stopped |
| Second confirm of the token | (first one wins) | "no pending hold" | "no pending hold" |

Expiry drops both. An open-mic "yes" still confirms nothing.

**Provider switched while held or running:** the call runs, the user is shown the
outcome, and the task ends; nothing is sent to the new provider. **Model
request fails on resume:** the user is told the action ran and wasn't checked.

**Deadline:** the task gets the time it had left, at least 30 s (never more
than `task_deadline_secs`).

**Evidence:** the prompt gains "say it worked only if a tool result shows it;
otherwise say it ran and you couldn't check". This is an instruction to the
model; the daemon can't enforce it.

## 6. A second risky step

The resumed loop runs the same gate on every call, so it parks a new hold with
a new token. An approval removes one token, and what runs is the stored
arguments, never a new message from the model. Test
`one_approval_runs_one_call`: confirm A; the model then asks for A again, and
then for A with other arguments. Each is held, the tool has run once, and the
old token is unknown.

The same-response rule stays: a risky call whose response says "confirmed" or
"proceeding" is denied, not held. So the history gets the bare result, with no
"CONFIRMED" wording for the model to echo.

## Gate and open question

No `cosmo-gate` change: `verdict_for_call` and the single-use `confirm_token`
are enough, and the added checks live in the daemon.

The hold shows only the tool name ("run_in_terminal"), so the user approves
arguments they can't see. Should this card show them on the hold (locally
only), or should that be its own card?
