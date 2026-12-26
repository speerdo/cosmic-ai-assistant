# Carrying on after a confirmation (CAA-13)

A confirmed call is checked again just before it runs, its result goes to the
model like any other tool result, and the task carries on. `cosmo-gate` is
unchanged: the gate's single-use token still decides what may be confirmed,
and these checks are the daemon's.

## What is kept with a hold

In memory, beside the gate's parked call (tool and exact arguments): what the
call would act on, the time the task had left, whether the request was typed
or spoken, the loop's round and repeat counts (so the caps cover the whole
task) and the provider's name and address. The messages are already in the
history.

Nothing goes to disk. A restart loses the hold and the history, so nothing can
run afterwards and `cosmo confirm` answers "no pending hold".

## The check before the call

Recorded at the hold and compared just before the call. On any difference, or
if it can't be read, the call doesn't run and the user is told why. If it
can't be read when the call is held, approving it could only fail, so the hold
is cancelled at once and the user is told, not asked.

| Held call | What must not have changed | Not checked |
| --- | --- | --- |
| `run_in_terminal` | Cosmo's tmux pane: id, running command, directory, cursor line. Screen focus doesn't matter | what that doesn't show: shell variables, aliases |
| agent input that names a window (`window_id`, `app_id`, …) | that window in `list_windows`: id, app id, title, and for `click`, `drag` and `scroll` its bounds, where reported | what is inside the window |
| `clipboard_get` | a hash of the clipboard, taken on this computer | nothing |
| everything else, including agent input that names no window | the focused window: compositor identifier, app id, title, and for `click`, `drag` and `scroll` its position and size | what is under the point or element; a tool's real target, if it isn't the focused window |

Content inside a window can change under the same title (a moved button,
another text field); seeing that needs CAA-8 and CAA-9. Position and size come
from COSMIC's toplevel protocol: a compositor that doesn't report them leaves
a moved window unnoticed. A terminal named by `tty`, `terminal_pid`,
`terminal_command` or `terminal_cwd` can't be checked, so that call is never
offered for approval.

Also at that moment: a locked screen runs nothing, the gate's verdict is taken
again (so screen tools need an unlocked screen), and a hold past 120 s is
refused.

Agent input includes the window tools: `activate_window`, `move_window` and
`resize_window` are checked by the window they name.

## When a hold is offered

A hold is listed, announced and shown as waiting only once what it would act on
has been noted. If Stop, a new instruction, `cosmo cancel` or expiry gets there
first, it is cancelled: the history says it didn't run and nothing is kept.

## `cosmo confirm` and focus

A call checked against the focused window runs only while that window has
focus. If it hasn't when the approval arrives, Cosmo shows "Switch back to
<app>, and I'll run it." and waits up to 10 s. The window has to keep focus
for half a second, so passing over it with Alt-Tab doesn't count. The lock and
the verdict are checked before the wait, so a locked screen is refused at once,
and again after it, with the target. Cosmo never moves focus itself.

Until the call starts to run, Stop, a new instruction, `cosmo cancel <token>`
or Ctrl-C in `cosmo confirm` (which sends that cancel) takes the approval back:
nothing runs, and the history says so at once, before any later turn reads it.
It reads "running now" only once it is.

From Cosmo's own tmux pane, `cosmo confirm` of a terminal command is refused
and the hold kept: the pane is busy running `cosmo confirm`, and the command
would be typed into it.

## After the action

`cosmo confirm` answers once the action has run, then keeps printing until the
task replies, holds again or ends. Ctrl-C then ends only the printing. A
spoken or typed "yes" behaves the same way. The answer says whether the task
carries on (`continues`); older clients ignore it, and older overlays and
applets already handle the events that follow. A refused call answers with an
error starting "not run:".

The result replaces "HELD" in the history as it came from the tool, through
the same filters and per-tool limits, with no wording about approval. The hold
for `clipboard_get` says so: what's in the clipboard goes to the AI provider.

The task gets the time it had left, at least 30 s (never more than
`task_deadline_secs`). Waiting for the user costs none of it.

The task ends after the action, and the user is told, when:

- the provider's name or address is no longer the one the task began with:
  nothing is sent to it;
- the held call has dropped out of the trimmed history.

It also ends, as any task does, on Stop or a new instruction. It is in hand
from the moment the action ends, so there is no gap in which a Stop finds
nothing. One that is stopped or replaced before it reaches the model announces
nothing, and writes to the history only if the call's result is still the last
thing in it.

If the model request after the action fails, the failure notice adds that the
action had already run and couldn't be checked. If Cosmo itself fails while
running an approved call, it says the outcome is unknown.

The prompt says to claim success only when a tool result shows it, and
otherwise to say it ran and couldn't be checked. That is an instruction to the
model; the daemon can't enforce it.

## A second risky step

The resumed loop runs the same gate on every call, so a risky one is held with
a new token. An approval removes one token, and what runs is the stored
arguments, never a new message from the model (`one_approval_runs_one_call`).

A risky call whose response also says it was "confirmed" or is "proceeding" is
refused, not held, as before. The user is told at the end of the reply, unless
that exact call was held or run later in the task.
